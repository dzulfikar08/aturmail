//! A small in-process Mailflare server on loopback HTTP for tests: one mailbox, the
//! `/api/v1` endpoints Overlook uses, a change feed with tombstones, and the realtime
//! WebSocket. It is not a reference implementation; it keeps just enough state to check the
//! provider's requests and their effects.

use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const API_KEY: &str = "ep_fake_key";
pub const MAILBOX: &str = "mbx_1";
pub const ADDRESS: &str = "me@example.com";
/// Another address the fake mailbox may send as (it receives on a second domain).
pub const ALIAS: &str = "me@second.example";
const BASE_TIME: i64 = 1_764_756_000_000;

#[derive(Default)]
pub struct State {
    pub rows: BTreeMap<String, Value>,
    pub bodies: BTreeMap<String, (Option<String>, Option<String>)>,
    /// Attachment id → (message id, filename, type, bytes, inline content id).
    pub attachments: BTreeMap<String, (String, String, String, Vec<u8>, Option<String>)>,
    pub folders: Vec<Value>,
    /// Change sequence of each row, and of each tombstone.
    seq: BTreeMap<String, u64>,
    tombstones: BTreeMap<String, u64>,
    next_seq: u64,
    next_id: u64,
    /// Every request as "METHOD /path".
    pub requests: Vec<String>,
    /// JSON bodies of `POST /send`.
    pub sent: Vec<Value>,
    pub capabilities: Vec<String>,
    /// Realtime events queued for connected sockets.
    events: Vec<String>,
    pub stop: bool,
}

fn iso(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map(|t| t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default()
}

impl State {
    fn bump(&mut self, id: &str) {
        self.next_seq += 1;
        let seq = self.next_seq;
        self.seq.insert(id.to_owned(), seq);
        if let Some(row) = self.rows.get_mut(id) {
            row["updatedAt"] = json!(iso(BASE_TIME + 3_600_000 + seq as i64));
        }
        self.events.push(json!({"type": "message_changed", "messageId": id, "mailboxId": MAILBOX}).to_string());
    }

    fn new_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_{}", self.next_id)
    }

    /// Adds a message row; `minutes` after the base time is its `createdAt`.
    pub fn add(&mut self, id: &str, status: &str, direction: &str, minutes: i64, subject: &str) {
        let from = if direction == "outbound" { ADDRESS.to_owned() } else { "Ada <ada@corp.io>".to_owned() };
        let to = if direction == "outbound" { "Ada <ada@corp.io>".to_owned() } else { ADDRESS.to_owned() };
        self.rows.insert(id.to_owned(), json!({
            "id": id, "userId": "usr_1", "mailboxId": MAILBOX, "direction": direction, "providerMessageId": null, "folderId": null,
            "fromAddr": from, "toAddr": to, "ccAddr": null, "bccAddr": null, "subject": subject, "snippet": format!("About {subject}"),
            "status": status, "read": false, "starred": false, "snoozedUntil": null, "threadId": null,
            "createdAt": iso(BASE_TIME + minutes * 60_000), "updatedAt": "", "messageIdHeader": format!("<{id}@corp.io>"), "inReplyTo": null, "references": null,
        }));
        self.bodies.insert(id.to_owned(), (Some(format!("Body of {subject}")), Some(format!("<p>Body of {subject}</p>"))));
        self.bump(id);
        self.events.push(json!({"type": "new_message", "messageId": id, "mailboxId": MAILBOX}).to_string());
    }

    pub fn set(&mut self, id: &str, key: &str, value: Value) {
        if let Some(row) = self.rows.get_mut(id) {
            row[key] = value;
        }
        self.bump(id);
    }

    pub fn remove(&mut self, id: &str) {
        self.rows.remove(id);
        self.seq.remove(id);
        self.next_seq += 1;
        self.tombstones.insert(id.to_owned(), self.next_seq);
        self.events.push(json!({"type": "message_deleted", "messageId": id, "mailboxId": MAILBOX}).to_string());
    }

    pub fn add_folder(&mut self, id: &str, name: &str, parent: Option<&str>) {
        self.folders.push(json!({"id": id, "mailboxId": MAILBOX, "name": name, "parentId": parent, "color": null, "unread": 0, "total": 0}));
    }

    pub fn row(&self, id: &str) -> Option<&Value> {
        self.rows.get(id)
    }

    fn in_view(row: &Value, folder: &str) -> bool {
        let status = row["status"].as_str().unwrap_or("");
        match folder {
            "inbox" => status == "received" && row["folderId"].is_null(),
            "drafts" => status == "draft",
            other => status == other,
        }
    }

    fn raw(&self, id: &str) -> Option<Vec<u8>> {
        let row = self.rows.get(id)?;
        let (text, html) = self.bodies.get(id).cloned().unwrap_or_default();
        let mut out = format!("Message-ID: {}\r\nFrom: {}\r\nTo: {}\r\n", row["messageIdHeader"].as_str().map(str::to_owned).unwrap_or(format!("<{id}@mailflare.local>")), row["fromAddr"].as_str().unwrap_or(""), row["toAddr"].as_str().unwrap_or(""));
        for (key, header) in [("ccAddr", "Cc"), ("bccAddr", "Bcc")] {
            if let Some(v) = row[key].as_str().filter(|v| !v.is_empty()) {
                out.push_str(&format!("{header}: {v}\r\n"));
            }
        }
        out.push_str(&format!("Subject: {}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b1\r\n\r\n", row["subject"].as_str().unwrap_or("")));
        out.push_str(&format!("--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n", text.unwrap_or_default()));
        if let Some(html) = html {
            out.push_str(&format!("--b1\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n"));
        }
        out.push_str("--b1--\r\n");
        Some(out.into_bytes())
    }

    fn store_attachments(&mut self, id: &str, list: Option<&Value>) {
        let Some(list) = list.and_then(Value::as_array) else { return };
        self.attachments.retain(|_, a| a.0 != id);
        for a in list {
            let aid = self.new_id("att");
            let bytes = base64::engine::general_purpose::STANDARD.decode(a["contentBase64"].as_str().unwrap_or("")).unwrap_or_default();
            self.attachments.insert(aid, (id.to_owned(), a["filename"].as_str().unwrap_or("").to_owned(), a["type"].as_str().unwrap_or("").to_owned(), bytes, None));
        }
    }

    fn write_fields(&mut self, id: &str, body: &Value) {
        if let Some(row) = self.rows.get_mut(id) {
            for (from, to) in [("to", "toAddr"), ("cc", "ccAddr"), ("bcc", "bccAddr"), ("from", "fromAddr"), ("subject", "subject"), ("inReplyTo", "inReplyTo"), ("references", "references")] {
                if let Some(v) = body.get(from) {
                    row[to] = v.clone();
                }
            }
        }
        self.bodies.insert(id.to_owned(), (body["text"].as_str().map(str::to_owned), body["html"].as_str().map(str::to_owned)));
    }
}

pub struct FakeMailflare {
    address: SocketAddr,
    pub state: Arc<Mutex<State>>,
    worker: Option<JoinHandle<()>>,
}

impl FakeMailflare {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            capabilities: ["folders", "move-folder-id", "star", "permanent-delete", "raw", "threading-headers", "draft-update", "draft-attachments", "changes", "messages-before-cursor", "realtime-api-key"].map(str::to_owned).to_vec(),
            ..Default::default()
        }));
        let shared = state.clone();
        let worker = std::thread::spawn(move || loop {
            if shared.lock().unwrap().stop {
                break;
            }
            match listener.accept() {
                Ok((socket, _)) => {
                    let shared = shared.clone();
                    std::thread::spawn(move || serve(socket, &shared));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
                Err(_) => break,
            }
        });
        Self { address, state, worker: Some(worker) }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.address.port())
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
}

impl Drop for FakeMailflare {
    fn drop(&mut self) {
        self.state.lock().unwrap().stop = true;
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Value,
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let length: usize = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), url::form_urlencoded::parse(q.as_bytes()).into_owned().collect()),
        None => (target, BTreeMap::new()),
    };
    Some(Request { method, path, query, headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null) })
}

fn respond(socket: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = socket.write_all(head.as_bytes());
    let _ = socket.write_all(body);
    let _ = socket.flush();
}

fn serve(socket: TcpStream, shared: &Arc<Mutex<State>>) {
    socket.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let Some(request) = read_request(&mut reader) else { return };
    let mut socket = socket;
    if request.headers.get("authorization").map(String::as_str) != Some(&format!("Bearer {API_KEY}")) {
        return respond(&mut socket, 401, "application/json", br#"{"error":"Unauthorized"}"#);
    }
    if request.path == "/api/realtime" {
        return realtime(socket, reader, &request, shared);
    }
    let result = {
        let mut state = shared.lock().unwrap();
        state.requests.push(format!("{} {}", request.method, request.path));
        route(&mut state, &request)
    };
    match result {
        Reply::Json(status, v) => respond(&mut socket, status, "application/json", v.to_string().as_bytes()),
        Reply::Bytes(bytes) => respond(&mut socket, 200, "application/octet-stream", &bytes),
    }
}

/// Upgrades to a WebSocket and forwards queued events until the client leaves.
fn realtime(socket: TcpStream, reader: BufReader<TcpStream>, request: &Request, shared: &Arc<Mutex<State>>) {
    // The request line and headers were read already: answer the handshake by hand.
    let key = request.headers.get("sec-websocket-key").cloned().unwrap_or_default();
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let mut socket = socket;
    let _ = socket.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes());
    drop(reader);
    socket.set_read_timeout(Some(Duration::from_millis(50))).ok();
    let mut ws = tungstenite::WebSocket::from_raw_socket(socket, tungstenite::protocol::Role::Server, None);
    shared.lock().unwrap().events.clear();
    loop {
        let pending: Vec<String> = {
            let mut state = shared.lock().unwrap();
            if state.stop {
                return;
            }
            std::mem::take(&mut state.events)
        };
        for event in pending {
            if ws.send(tungstenite::Message::Text(event.into())).is_err() {
                return;
            }
        }
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) if t.as_str() == "ping" => {
                let _ = ws.send(tungstenite::Message::Text("pong".into()));
            }
            Ok(tungstenite::Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

enum Reply {
    Json(u16, Value),
    Bytes(Vec<u8>),
}

fn not_found() -> Reply {
    Reply::Json(404, json!({"error": "Not found"}))
}

fn route(state: &mut State, r: &Request) -> Reply {
    let path = r.path.trim_start_matches("/api/v1/");
    let segments: Vec<&str> = path.split('/').collect();
    match (r.method.as_str(), segments.as_slice()) {
        ("GET", ["me"]) => Reply::Json(200, json!({"userId": "usr_1", "email": ADDRESS, "role": "user", "scopes": ["read", "write", "send"], "apiVersion": "1.1", "capabilities": state.capabilities})),
        ("GET", ["mailboxes"]) => Reply::Json(200, json!({"mailboxes": [{"id": MAILBOX, "address": ADDRESS, "displayName": "Me Myself", "permission": "owner", "sendAs": [ADDRESS], "unread": 1, "total": 2}]})),
        ("GET", ["folders"]) => Reply::Json(200, json!({"folders": state.folders})),
        ("POST", ["folders"]) => {
            let name = r.body["name"].as_str().unwrap_or("").to_owned();
            if state.folders.iter().any(|f| f["name"].as_str() == Some(name.as_str())) {
                return Reply::Json(409, json!({"error": "A folder with that name already exists"}));
            }
            let id = state.new_id("fld");
            state.add_folder(&id, &name, r.body["parentId"].as_str());
            Reply::Json(201, json!({"folder": state.folders.last()}))
        }
        ("PATCH", ["folders", id]) => {
            let Some(folder) = state.folders.iter_mut().find(|f| f["id"].as_str() == Some(id)) else { return not_found() };
            if let Some(name) = r.body.get("name") {
                folder["name"] = name.clone();
            }
            if let Some(parent) = r.body.get("parentId") {
                folder["parentId"] = parent.clone();
            }
            Reply::Json(200, json!({"folder": folder}))
        }
        ("DELETE", ["folders", id]) => {
            let before = state.folders.len();
            state.folders.retain(|f| f["id"].as_str() != Some(id));
            if state.folders.len() == before {
                return not_found();
            }
            let filed: Vec<String> = state.rows.iter().filter(|(_, r)| r["folderId"].as_str() == Some(id)).map(|(k, _)| k.clone()).collect();
            for m in &filed {
                state.set(m, "folderId", Value::Null);
            }
            Reply::Json(200, json!({"success": true, "movedMessages": filed.len()}))
        }
        ("GET", ["changes"]) => {
            let after: u64 = match r.query.get("cursor") {
                None => 0,
                Some(c) => match c.strip_prefix("c").and_then(|n| n.parse().ok()) {
                    Some(n) => n,
                    None => return Reply::Json(400, json!({"error": "Invalid cursor"})),
                },
            };
            let limit: usize = r.query.get("limit").and_then(|l| l.parse().ok()).unwrap_or(200);
            // One sequence for writes and deletes; a page is the next `limit` of them.
            let mut feed: Vec<(u64, &String, bool)> = state.seq.iter().map(|(id, s)| (*s, id, false)).chain(state.tombstones.iter().map(|(id, s)| (*s, id, true))).filter(|(s, _, _)| *s > after).collect();
            feed.sort();
            let more = feed.len() > limit;
            feed.truncate(limit);
            let cursor = feed.last().map(|f| f.0).unwrap_or(after);
            let rows: Vec<Value> = feed.iter().filter(|f| !f.2).filter_map(|(_, id, _)| state.rows.get(*id).cloned()).collect();
            let gone: Vec<&String> = feed.iter().filter(|f| f.2).map(|(_, id, _)| *id).collect();
            Reply::Json(200, json!({"changed": rows, "deleted": gone, "cursor": format!("c{cursor}"), "hasMore": more}))
        }
        ("GET", ["messages"]) => {
            let folder = r.query.get("folder").map(String::as_str);
            let direction = r.query.get("direction").map(String::as_str);
            let limit: usize = r.query.get("limit").and_then(|l| l.parse().ok()).unwrap_or(50);
            let mut rows: Vec<&Value> = state.rows.values().filter(|row| folder.is_none_or(|f| State::in_view(row, f)) && direction.is_none_or(|d| row["direction"].as_str() == Some(d))).collect();
            rows.sort_by(|a, b| (b["createdAt"].as_str(), b["id"].as_str()).cmp(&(a["createdAt"].as_str(), a["id"].as_str())));
            if let (Some(before), Some(before_id)) = (r.query.get("before"), r.query.get("beforeId")) {
                rows.retain(|row| (row["createdAt"].as_str().unwrap_or(""), row["id"].as_str().unwrap_or("")) < (before.as_str(), before_id.as_str()));
            }
            let more = rows.len() > limit;
            rows.truncate(limit);
            let next = if more { rows.last().map(|l| json!({"before": l["createdAt"], "beforeId": l["id"]})).unwrap_or(Value::Null) } else { Value::Null };
            Reply::Json(200, json!({"messages": rows, "nextCursor": next}))
        }
        ("GET", ["messages", id]) => {
            let Some(row) = state.rows.get(*id) else { return not_found() };
            let (text, html) = state.bodies.get(*id).cloned().unwrap_or_default();
            let attachments: Vec<Value> = state.attachments.iter().filter(|(_, a)| a.0 == *id).map(|(aid, a)| json!({"id": aid, "messageId": id, "filename": a.1, "type": a.2, "size": a.3.len(), "disposition": if a.4.is_some() { "inline" } else { "attachment" }, "contentId": a.4})).collect();
            Reply::Json(200, json!({"message": row, "body": {"textBody": text, "htmlBody": html}, "attachments": attachments, "unsubscribeUrl": null}))
        }
        ("GET", ["messages", id, "raw"]) => state.raw(id).map(Reply::Bytes).unwrap_or_else(not_found),
        ("GET", ["attachments", id]) => state.attachments.get(*id).map(|a| Reply::Bytes(a.3.clone())).unwrap_or_else(not_found),
        ("POST", ["messages", id, action]) => {
            if !state.rows.contains_key(*id) {
                return not_found();
            }
            match *action {
                "read" => state.set(id, "read", r.body["read"].clone()),
                "star" => state.set(id, "starred", r.body["starred"].clone()),
                "move" => match (r.body.get("folder").and_then(Value::as_str), r.body.get("folderId").and_then(Value::as_str)) {
                    (Some(folder), None) => {
                        let status = if folder == "inbox" { "received" } else { folder };
                        state.rows.get_mut(*id).unwrap()["folderId"] = Value::Null;
                        state.set(id, "status", json!(status));
                    }
                    (None, Some(folder)) => {
                        if !state.folders.iter().any(|f| f["id"].as_str() == Some(folder)) {
                            return not_found();
                        }
                        state.rows.get_mut(*id).unwrap()["status"] = json!("received");
                        state.set(id, "folderId", json!(folder));
                    }
                    _ => return Reply::Json(400, json!({"error": "Specify exactly one of folder or folderId"})),
                },
                _ => return not_found(),
            }
            Reply::Json(200, json!({"success": true}))
        }
        ("DELETE", ["messages", id]) | ("DELETE", ["drafts", id]) => {
            if !state.rows.contains_key(*id) {
                return not_found();
            }
            state.remove(id);
            Reply::Json(200, json!({"success": true}))
        }
        ("POST", ["send"]) => {
            if r.body["subject"].as_str().unwrap_or("").is_empty() || !matches!(r.body["from"].as_str(), Some(ADDRESS | ALIAS)) {
                return Reply::Json(400, json!({"error": {"formErrors": [], "fieldErrors": {"subject": ["Required"]}}}));
            }
            state.sent.push(r.body.clone());
            let id = state.new_id("msg");
            state.add(&id, "sent", "outbound", 600, r.body["subject"].as_str().unwrap_or(""));
            state.rows.get_mut(&id).unwrap()["messageIdHeader"] = json!(format!("<cf-{id}@example.com>"));
            state.rows.get_mut(&id).unwrap()["createdAt"] = json!(iso(overlook_core::time::now()));
            state.write_fields(&id, &r.body);
            state.store_attachments(&id, r.body.get("attachments"));
            Reply::Json(200, json!({"messageId": id}))
        }
        ("POST", ["drafts"]) => {
            let id = state.new_id("msg");
            state.add(&id, "draft", "outbound", 500, "");
            state.write_fields(&id, &r.body);
            state.store_attachments(&id, r.body.get("attachments"));
            state.bump(&id);
            Reply::Json(201, json!({"draft": {"id": id, "mailboxId": MAILBOX, "from": ADDRESS}}))
        }
        ("PATCH", ["drafts", id]) => {
            if state.rows.get(*id).and_then(|r| r["status"].as_str()) != Some("draft") {
                return Reply::Json(404, json!({"error": "Draft not found"}));
            }
            state.write_fields(id, &r.body);
            state.store_attachments(id, r.body.get("attachments"));
            state.bump(id);
            Reply::Json(200, json!({"draft": {"id": id, "mailboxId": MAILBOX, "from": ADDRESS}}))
        }
        _ => not_found(),
    }
}
