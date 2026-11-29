//! A relay in front of the wiki that counts the requests asking whom the
//! wiki serves the credential as: what `writes` holds to one for a sync, the
//! writes and the refreshes of one built source.
//!
//! It takes one request per connection: it reads the request whole (a body
//! by its `Content-Length`, which the SDK's client always sends), passes it
//! on with `Connection: close`, and copies the answer back byte for byte
//! until the wiki closes. Plain HTTP only, which is what the test wiki
//! speaks behind its tunnel.
//!
//! Told to, it drops every request's credential, so the wiki serves it as
//! the guest: what a password changed in XWiki alone looks like to a source
//! that kept its login.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A running relay.
pub struct Relay {
    /// The base URL to build a source with: the wiki's, on the relay.
    pub base_url: String,
    asks: Arc<AtomicU32>,
    as_guest: Arc<AtomicBool>,
}

impl Relay {
    /// A relay for the wiki at `base_url` (`http://host:port/path`),
    /// counting requests for `counted_path` (the path, no query).
    ///
    /// # Panics
    ///
    /// On a base URL that is not plain HTTP, or a port it cannot bind.
    pub async fn start(base_url: &str, counted_path: String) -> Self {
        let rest = base_url
            .strip_prefix("http://")
            .expect("the relay speaks plain HTTP");
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let upstream = authority.to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("bound").port();
        let asks = Arc::new(AtomicU32::new(0));
        let as_guest = Arc::new(AtomicBool::new(false));
        let (counter, guest) = (asks.clone(), as_guest.clone());
        tokio::spawn(async move {
            while let Ok((down, _)) = listener.accept().await {
                let (upstream, counted, counter, guest) = (
                    upstream.clone(),
                    counted_path.clone(),
                    counter.clone(),
                    guest.clone(),
                );
                tokio::spawn(async move {
                    let _ = relay(down, &upstream, &counted, &counter, &guest).await;
                });
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}{path}"),
            asks,
            as_guest,
        }
    }

    /// From now on, pass every request on without its credential.
    pub fn drop_credentials(&self) {
        self.as_guest.store(true, Ordering::SeqCst);
    }

    /// How many requests for the counted path went through.
    #[must_use]
    pub fn asks(&self) -> u32 {
        self.asks.load(Ordering::SeqCst)
    }
}

async fn relay(
    mut down: TcpStream,
    upstream: &str,
    counted: &str,
    asks: &AtomicU32,
    as_guest: &AtomicBool,
) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let head_end = loop {
        let n = down.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..n]);
        if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
    };
    let head = String::from_utf8_lossy(&request[..head_end]).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() < head_end + 4 + length {
        let n = down.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..n]);
    }
    let target = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default();
    if target.split('?').next() == Some(counted) {
        asks.fetch_add(1, Ordering::SeqCst);
    }
    let guest = as_guest.load(Ordering::SeqCst);
    let mut out = String::new();
    for line in head.split("\r\n") {
        let lower = line.to_ascii_lowercase();
        if !lower.starts_with("connection:")
            && !lower.starts_with("keep-alive:")
            && !(guest && lower.starts_with("authorization:"))
        {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut up = TcpStream::connect(upstream).await?;
    up.write_all(out.as_bytes()).await?;
    up.write_all(&request[head_end + 4..]).await?;
    tokio::io::copy(&mut up, &mut down).await?;
    down.shutdown().await
}
