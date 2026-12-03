//! Live updates from Mailflare's realtime WebSocket (`GET /api/realtime`).
//!
//! The socket's events are hints: on any event for the watched mailbox, and on every
//! (re)connect, the callback asks for a sync, which reads the change feed. A `ping` goes out
//! every 30 seconds of silence; a lost connection is retried with backoff. Dropping the
//! watcher stops its thread.

use super::api::MailflareClient;
use crate::imap::connection::{tcp_connect, wrap_tls, Stream};
use overlook_core::{Security, ServerEndpoint};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, info};
use tungstenite::client::IntoClientRequest;
use tungstenite::Message as Frame;

/// Silence after which a `ping` is sent.
const PING_EVERY: Duration = Duration::from_secs(30);
/// How long a connect or handshake may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Why a connection ended.
enum Ended {
    Stopped,
    /// The server refused the key: no point retrying until the user enters a new one.
    Refused,
    Lost { worked: bool },
}

/// A running realtime thread. Dropping it stops the thread.
pub struct RealtimeWatcher {
    stop: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<TcpStream>>>,
    thread: Option<JoinHandle<()>>,
    tag: usize,
}

impl RealtimeWatcher {
    /// Starts watching `mailbox_id`. `on_change` runs on the watcher's thread after every
    /// connect and for every event about the mailbox.
    pub fn start(client: Arc<MailflareClient>, mailbox_id: String, on_change: impl Fn() + Send + Sync + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let socket: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
        let (thread_stop, thread_socket) = (stop.clone(), socket.clone());
        let thread = std::thread::Builder::new()
            .name("mailflare-realtime".into())
            .spawn(move || run(&client, &mailbox_id, &thread_stop, &thread_socket, &on_change))
            .ok();
        Self { stop, socket, thread, tag: 0 }
    }

    /// Attaches an opaque tag so a caller can tell whether a running watcher belongs to the
    /// current provider.
    pub fn with_tag(mut self, tag: usize) -> Self {
        self.tag = tag;
        self
    }

    pub fn tag(&self) -> usize {
        self.tag
    }

    /// Ends the thread: the flag is set and the open socket is shut down so a blocked read
    /// returns at once. Waits for the thread to finish.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(sock) = self.socket.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = sock.shutdown(Shutdown::Both);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for RealtimeWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(client: &MailflareClient, mailbox_id: &str, stop: &AtomicBool, socket: &Mutex<Option<TcpStream>>, on_change: &(dyn Fn() + Send + Sync)) {
    let mut failures = 0u32;
    while !stop.load(Ordering::SeqCst) {
        match connect_and_listen(client, mailbox_id, stop, socket, on_change) {
            Ended::Stopped => break,
            Ended::Refused => {
                info!("mailflare realtime: the server refused the API key; live updates stop until it is replaced");
                break;
            }
            Ended::Lost { worked } => {
                failures = if worked { 1 } else { failures + 1 };
                let wait = Duration::from_secs(crate::backoff_seconds(failures).min(120));
                debug!("mailflare realtime: connection lost; retrying in {}s", wait.as_secs());
                sleep_unless_stopped(stop, wait);
            }
        }
        *socket.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    let until = Instant::now() + total;
    while !stop.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(250).min(until.saturating_duration_since(Instant::now())));
    }
}

/// The WebSocket address for a server root: `https` becomes `wss`, `http` becomes `ws`.
pub fn realtime_url(base_url: &str) -> Option<(String, String, u16, bool)> {
    let url = url::Url::parse(base_url).ok()?;
    let tls = match url.scheme() {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    let host = url.host_str()?.trim_start_matches('[').trim_end_matches(']').to_owned();
    let port = url.port_or_known_default()?;
    let path = format!("{}/api/realtime", url.path().trim_end_matches('/'));
    let authority = match url.port() {
        Some(p) => format!("{}:{p}", url.host_str()?),
        None => url.host_str()?.to_owned(),
    };
    Some((format!("{}://{authority}{path}", if tls { "wss" } else { "ws" }), host, port, tls))
}

fn connect_and_listen(client: &MailflareClient, mailbox_id: &str, stop: &AtomicBool, socket: &Mutex<Option<TcpStream>>, on_change: &(dyn Fn() + Send + Sync)) -> Ended {
    let Some((url, host, port, tls)) = realtime_url(client.base_url()) else { return Ended::Refused };
    let endpoint = ServerEndpoint::new(host, port, if tls { Security::Tls } else { Security::None }, "");
    let Ok(tcp) = tcp_connect(&endpoint, CONNECT_TIMEOUT) else { return Ended::Lost { worked: false } };
    let Ok(control) = tcp.try_clone() else { return Ended::Lost { worked: false } };
    *socket.lock().unwrap_or_else(|p| p.into_inner()) = control.try_clone().ok();
    if stop.load(Ordering::SeqCst) {
        return Ended::Stopped;
    }
    let stream = if tls {
        match wrap_tls(&endpoint, tcp) {
            Ok(s) => s,
            Err(_) => return Ended::Lost { worked: false },
        }
    } else {
        Stream::Plain(tcp)
    };
    let Ok(mut request) = url.as_str().into_client_request() else { return Ended::Refused };
    let Ok(auth) = format!("Bearer {}", client.api_key()).parse() else { return Ended::Refused };
    request.headers_mut().insert("Authorization", auth);
    let mut ws = match tungstenite::client::client(request, stream) {
        Ok((ws, _)) => ws,
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) if matches!(response.status().as_u16(), 401 | 403) => return Ended::Refused,
        Err(_) => return Ended::Lost { worked: false },
    };
    let _ = control.set_read_timeout(Some(PING_EVERY));
    info!("mailflare realtime: connected");
    // Anything may have changed while the socket was down.
    on_change();
    let mut awaiting_pong = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = ws.close(None);
            return Ended::Stopped;
        }
        match ws.read() {
            Ok(Frame::Text(text)) => {
                let text = text.as_str();
                if text.trim() == "pong" {
                    awaiting_pong = false;
                    continue;
                }
                if concerns(text, mailbox_id) {
                    on_change();
                }
            }
            Ok(Frame::Ping(_) | Frame::Pong(_) | Frame::Binary(_) | Frame::Frame(_)) => {}
            Ok(Frame::Close(_)) => return Ended::Lost { worked: true },
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if stop.load(Ordering::SeqCst) {
                    return Ended::Stopped;
                }
                // A ping that got no answer for a whole interval: the connection is dead.
                if awaiting_pong {
                    return Ended::Lost { worked: true };
                }
                if ws.send(Frame::Text("ping".into())).is_err() {
                    return Ended::Lost { worked: true };
                }
                awaiting_pong = true;
            }
            Err(_) if stop.load(Ordering::SeqCst) => return Ended::Stopped,
            Err(_) => return Ended::Lost { worked: true },
        }
    }
}

/// Whether an event is about `mailbox_id` (events without a mailbox count).
pub fn concerns(text: &str, mailbox_id: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return false };
    if v.get("type").and_then(|t| t.as_str()).is_none() {
        return false;
    }
    v.get("mailboxId").and_then(|m| m.as_str()).is_none_or(|m| m == mailbox_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_urls_follow_the_server_scheme() {
        assert_eq!(realtime_url("https://mail.example.com").unwrap(), ("wss://mail.example.com/api/realtime".into(), "mail.example.com".into(), 443, true));
        assert_eq!(realtime_url("http://127.0.0.1:8787").unwrap(), ("ws://127.0.0.1:8787/api/realtime".into(), "127.0.0.1".into(), 8787, false));
    }

    #[test]
    fn only_events_for_the_mailbox_count() {
        assert!(concerns(r#"{"type":"new_message","messageId":"msg_1","mailboxId":"mbx_1"}"#, "mbx_1"));
        assert!(!concerns(r#"{"type":"message_changed","messageId":"msg_1","mailboxId":"mbx_2"}"#, "mbx_1"));
        assert!(concerns(r#"{"type":"message_deleted","messageId":"msg_1"}"#, "mbx_1"));
        assert!(!concerns("pong", "mbx_1"));
    }
}
