//! Serves the live stream to the renderer.
//!
//! Not [`crate::http`]: renderers want plain, unchunked HTTP with the DLNA
//! headers, ask with `HEAD` first, and open a second connection while the first
//! one is still running.

use std::io::{Read, Write};
use std::iter;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use log::{debug, info, warn};
use parking_lot::Mutex;

use super::media::Format;
use crate::http::{file_after_token, random_token};

type Chunk = Arc<[u8]>;

/// Chunks that wait for a slow renderer before the stream skips ahead.
const QUEUE: usize = 1024;
/// Fixed, so that a firewall can allow them. The renderer connects to us.
const PORTS: RangeInclusive<u16> = 47300..=47309;
const MAX_CONNECTIONS: usize = 16;
const MAX_REQUEST: u64 = 8192;
const TIMEOUT: Duration = Duration::from_secs(10);

struct Client {
    queue: SyncSender<Chunk>,
    /// Decoding can only start at a key frame, also after skipped chunks.
    waits_for_key: bool,
}

/// Hands the encoded stream to every connected client.
#[derive(Clone, Default)]
pub struct Broadcast {
    clients: Arc<Mutex<Vec<Client>>>,
    was_fetched: Arc<AtomicBool>,
}

impl Broadcast {
    pub fn push(&self, chunk: &Chunk, is_key: bool) {
        self.clients.lock().retain_mut(|client| {
            if client.waits_for_key && !is_key {
                return true;
            }
            client.waits_for_key = false;
            match client.queue.try_send(Arc::clone(chunk)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    client.waits_for_key = true;
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
    }

    /// Whether a renderer has asked for the stream yet.
    pub fn was_fetched(&self) -> bool {
        self.was_fetched.load(Ordering::Relaxed)
    }

    fn subscribe(&self) -> Receiver<Chunk> {
        let (queue, chunks) = sync_channel(QUEUE);
        self.clients.lock().push(Client {
            queue,
            waits_for_key: true,
        });
        self.was_fetched.store(true, Ordering::Relaxed);
        chunks
    }

    fn close(&self) {
        self.clients.lock().clear();
    }
}

/// Serves until dropped, under a URL that cannot be guessed.
pub struct StreamServer {
    port: u16,
    pub token: String,
    file_name: &'static str,
    stop: Arc<AtomicBool>,
    broadcast: Broadcast,
}

impl StreamServer {
    pub fn start(format: &Format, broadcast: Broadcast) -> Result<Self> {
        let listener = PORTS
            .chain(iter::once(0))
            .find_map(|port| TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).ok())
            .context("starting the stream server")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let server = Self {
            port,
            token: random_token(),
            file_name: format.file_name(),
            stop: Arc::new(AtomicBool::new(false)),
            broadcast: broadcast.clone(),
        };
        let site = Arc::new(Site {
            token: server.token.clone(),
            head: head(format),
            broadcast,
            connections: AtomicUsize::new(0),
        });
        let stop = Arc::clone(&server.stop);
        thread::Builder::new()
            .name("dlna-http".into())
            .spawn(move || accept(&listener, &site, &stop))?;
        info!("serving a DLNA stream on port {port}");
        Ok(server)
    }

    pub fn url(&self, own_address: IpAddr) -> String {
        let host = SocketAddr::new(own_address, self.port);
        format!("http://{host}/{}/{}", self.token, self.file_name)
    }
}

impl Drop for StreamServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.broadcast.close();
    }
}

struct Site {
    token: String,
    head: String,
    broadcast: Broadcast,
    connections: AtomicUsize,
}

/// The reply to `HEAD` and `GET`. A live stream has no length: it ends when the
/// connection does.
fn head(format: &Format) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nConnection: close\r\nCache-Control: no-cache\r\n\
         Accept-Ranges: none\r\ntransferMode.dlna.org: Streaming\r\n\
         contentFeatures.dlna.org: {}\r\n\r\n",
        format.mime,
        Format::features()
    )
}

fn accept(listener: &TcpListener, site: &Arc<Site>, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        let Ok((stream, peer)) = listener.accept() else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if site.connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            site.connections.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let connection = Arc::clone(site);
        let spawned = thread::Builder::new()
            .name("dlna-client".into())
            .spawn(move || {
                if let Err(e) = connection.answer(stream) {
                    debug!("{peer} left: {e:#}");
                }
                connection.connections.fetch_sub(1, Ordering::Relaxed);
            });
        if let Err(e) = spawned {
            site.connections.fetch_sub(1, Ordering::Relaxed);
            warn!("could not serve {peer}: {e}");
        }
    }
}

impl Site {
    fn answer(&self, mut stream: TcpStream) -> Result<()> {
        // Inherited from the listener on some systems.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.set_nodelay(true)?;

        let request = read_request(&mut stream)?;
        let mut words = request.split_whitespace();
        let (method, target) = (
            words.next().unwrap_or_default(),
            words.next().unwrap_or_default(),
        );
        if !matches!(method, "GET" | "HEAD") || file_after_token(target, &self.token).is_none() {
            stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            return Ok(());
        }
        debug!("{method} from {}", stream.peer_addr()?);
        stream.write_all(self.head.as_bytes())?;
        if method == "GET" {
            let chunks = self.broadcast.subscribe();
            while let Ok(chunk) = chunks.recv() {
                stream.write_all(&chunk)?;
            }
        }
        Ok(())
    }
}

/// The head of the request; none that a renderer sends has a body.
fn read_request(stream: &mut TcpStream) -> Result<String> {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    let mut limited = stream.take(MAX_REQUEST);
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        let length = limited.read(&mut buffer)?;
        if length == 0 {
            return Err(anyhow!("incomplete request"));
        }
        request.extend_from_slice(buffer.get(..length).unwrap_or_default());
    }
    Ok(String::from_utf8_lossy(&request).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlna::media::video_format;

    fn chunk(text: &str) -> Chunk {
        Arc::from(text.as_bytes())
    }

    fn request(server: &StreamServer, line: &str) -> TcpStream {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        write!(stream, "{line} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        stream
    }

    fn read_all(mut stream: TcpStream) -> String {
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        text
    }

    #[test]
    fn two_renderers_get_the_stream_from_a_key_frame_on() {
        let broadcast = Broadcast::default();
        let server = StreamServer::start(&video_format(&[]), broadcast.clone()).unwrap();
        let url = server.url(Ipv4Addr::LOCALHOST.into());
        let path = url.split_once(&server.port.to_string()).unwrap().1;

        let head = read_all(request(&server, &format!("HEAD {path}")));
        assert!(head.contains("Content-Type: video/mpeg\r\n"), "{head}");
        assert!(head.contains("contentFeatures.dlna.org: DLNA.ORG_OP=00"));
        assert!(!broadcast.was_fetched());

        let clients = [
            request(&server, &format!("GET {path}")),
            request(&server, &format!("GET {path}")),
        ];
        while broadcast.clients.lock().len() < 2 {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(broadcast.was_fetched());
        broadcast.push(&chunk("late-"), false);
        broadcast.push(&chunk("key-"), true);
        broadcast.push(&chunk("next"), false);
        drop(server);
        for client in clients {
            let reply = read_all(client);
            assert!(reply.ends_with("\r\n\r\nkey-next"), "{reply}");
        }
    }

    #[test]
    fn others_on_the_network_get_nothing() {
        let broadcast = Broadcast::default();
        let server = StreamServer::start(&video_format(&[]), broadcast.clone()).unwrap();
        for line in [
            "GET /screen.ts",
            "GET /wrong/screen.ts",
            &format!("POST /{}/screen.ts", server.token),
        ] {
            let reply = read_all(request(&server, line));
            assert!(reply.starts_with("HTTP/1.1 404"), "{line}: {reply}");
        }
        assert!(!broadcast.was_fetched());
    }

    #[test]
    fn a_stalled_renderer_continues_at_the_next_key_frame() {
        let broadcast = Broadcast::default();
        let chunks = broadcast.subscribe();
        for _ in 0..QUEUE {
            broadcast.push(&chunk("a"), true);
        }
        broadcast.push(&chunk("lost"), false);
        assert_eq!(chunks.try_iter().count(), QUEUE);
        broadcast.push(&chunk("undecodable"), false);
        broadcast.push(&chunk("key"), true);
        assert_eq!(&*chunks.try_recv().unwrap(), b"key");
        drop(chunks);
        broadcast.push(&chunk("a"), true);
        assert!(broadcast.clients.lock().is_empty());
    }
}
