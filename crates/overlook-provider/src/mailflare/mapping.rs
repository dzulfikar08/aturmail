//! Mailflare JSON to Overlook's domain types.
//!
//! Local ids are deterministic (`<account>:<msg_…>`) so a tombstone from the change feed
//! names the local row directly. Conversations are left empty: the sync engine threads
//! messages by `Message-ID` / `In-Reply-To` / `References`, which the rows carry.

use crate::mime::decode_rfc2047;
use overlook_core::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

/// The folders every mailbox has, as (provider id, kind, name).
pub const SYSTEM_FOLDERS: &[(&str, LabelKind, &str)] = &[
    ("inbox", LabelKind::Inbox, "Inbox"),
    ("sent", LabelKind::Sent, "Sent"),
    ("archived", LabelKind::Archive, "Archive"),
    ("spam", LabelKind::Spam, "Spam"),
    ("trash", LabelKind::Trash, "Trash"),
];

pub fn local_message_id(account: &AccountId, remote: &str) -> MessageId {
    MessageId(format!("{}:{remote}", account.0))
}

pub fn local_label_id(account: &AccountId, key: &str) -> LabelId {
    LabelId(format!("{}:{key}", account.0))
}

/// The Mailflare id of a local message: its provider id, or its local id without the prefix.
pub fn remote_id(account: &AccountId, message: &Message) -> Option<String> {
    message.provider_id.as_ref().map(|p| p.0.clone()).or_else(|| message.id.0.strip_prefix(&format!("{}:", account.0)).map(str::to_owned))
}

/// The labels of a mailbox: the system folders, then its custom folders by path.
pub fn labels(account: &AccountId, folders: &[Value]) -> Vec<Label> {
    let mut out: Vec<Label> = SYSTEM_FOLDERS
        .iter()
        .enumerate()
        .map(|(i, (key, kind, name))| Label {
            id: local_label_id(account, key),
            account_id: account.clone(),
            kind: *kind,
            name: (*name).to_owned(),
            provider_id: Some(ProviderId((*key).to_owned())),
            color: None,
            sort_order: i as i32,
        })
        .collect();
    let mut user: Vec<(String, String)> = folder_paths(folders).into_iter().collect();
    user.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    for (i, (id, path)) in user.into_iter().enumerate() {
        out.push(Label { id: local_label_id(account, &id), account_id: account.clone(), kind: LabelKind::User, name: path, provider_id: Some(ProviderId(id)), color: None, sort_order: 100 + i as i32 });
    }
    out
}

/// Each custom folder's id with its full path ("Parent/Child"). A parent that is missing
/// (or a loop) ends the path where it breaks.
pub fn folder_paths(folders: &[Value]) -> HashMap<String, String> {
    let by_id: HashMap<&str, (&str, Option<&str>)> = folders
        .iter()
        .filter_map(|f| Some((f.get("id")?.as_str()?, (f.get("name")?.as_str()?, f.get("parentId").and_then(Value::as_str)))))
        .collect();
    let mut out = HashMap::new();
    for (id, (name, parent)) in &by_id {
        let mut parts = vec![name.trim().to_owned()];
        let mut seen = BTreeSet::from([*id]);
        let mut next = *parent;
        while let Some(p) = next {
            if !seen.insert(p) {
                break;
            }
            let Some((pname, pparent)) = by_id.get(p) else { break };
            parts.push(pname.trim().to_owned());
            next = *pparent;
        }
        parts.reverse();
        out.insert((*id).to_owned(), parts.join("/"));
    }
    out
}

/// Where a message row is filed, as a folder key (`inbox`, `sent`, …, or a custom folder id).
/// `None` for rows Overlook does not list as mail: drafts (synchronized as drafts), and
/// outgoing mail still queued or that failed.
pub fn folder_key(row: &Value) -> Option<String> {
    let status = row.get("status").and_then(Value::as_str).unwrap_or("received");
    let outbound = row.get("direction").and_then(Value::as_str) == Some("outbound");
    match status {
        "received" => Some(row.get("folderId").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("inbox").to_owned()),
        "sent" => Some("sent".into()),
        "archived" => Some("archived".into()),
        "trash" => Some("trash".into()),
        "spam" => Some("spam".into()),
        "draft" | "queued" | "failed" => None,
        // A status this version doesn't know: show it where its direction suggests.
        _ => Some(if outbound { "sent" } else { "inbox" }.into()),
    }
}

/// Parses an ISO 8601 time to milliseconds.
pub fn parse_time(v: Option<&Value>) -> Option<i64> {
    let s = v?.as_str()?;
    s.parse::<jiff::Timestamp>().ok().map(|t| t.as_millisecond())
}

pub fn created_at(row: &Value) -> i64 {
    parse_time(row.get("createdAt")).unwrap_or(0)
}

fn addresses(row: &Value, key: &str) -> Vec<Address> {
    row.get(key).and_then(Value::as_str).map(|s| Address::parse_list(&decode_rfc2047(s))).unwrap_or_default()
}

fn header_id(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(|s| if s.starts_with('<') { s.to_owned() } else { format!("<{s}>") })
}

/// Maps a message row (from a list or the change feed) to a header-only message: no body,
/// no attachments. `None` for rows that aren't listed as mail (see [`folder_key`]) or whose
/// folder Overlook doesn't know.
pub fn message_from_row(account: &Account, row: &Value, labels: &[Label]) -> Option<Message> {
    let id = row.get("id")?.as_str()?;
    let key = folder_key(row)?;
    // A folder made after the labels were listed waits in the Inbox until the next sync.
    let find = |key: &str| labels.iter().find(|l| l.provider_id.as_ref().is_some_and(|p| p.0 == key)).map(|l| l.id.clone());
    let label = find(&key).or_else(|| find("inbox")).unwrap_or_else(|| local_label_id(&account.id, "inbox"));
    let outbound = row.get("direction").and_then(Value::as_str) == Some("outbound");
    let from_header = row.get("fromAddr").and_then(Value::as_str).map(decode_rfc2047).unwrap_or_default();
    let mut from = Address::parse_list(&from_header).into_iter().next().unwrap_or_default();
    if from.name.is_none() {
        from.name = row.get("fromContactName").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    }
    let references = row.get("references").and_then(Value::as_str).map(|r| r.split_whitespace().map(|s| if s.starts_with('<') { s.to_owned() } else { format!("<{s}>") }).collect()).unwrap_or_default();
    Some(Message {
        id: local_message_id(&account.id, id),
        account_id: account.id.clone(),
        conversation_id: ConversationId(String::new()),
        provider_id: Some(ProviderId(id.to_owned())),
        from,
        to: addresses(row, "toAddr"),
        cc: addresses(row, "ccAddr"),
        bcc: addresses(row, "bccAddr"),
        reply_to: None,
        subject: row.get("subject").and_then(Value::as_str).map(decode_rfc2047).unwrap_or_default(),
        snippet: row.get("snippet").and_then(Value::as_str).map(|s| clean_snippet(s, 160)).unwrap_or_default(),
        body: Body::default(),
        date: created_at(row),
        // Sent mail is the user's own; the server may not mark it read.
        is_read: row.get("read").and_then(Value::as_bool).unwrap_or(false) || outbound,
        is_starred: row.get("starred").and_then(Value::as_bool).unwrap_or(false),
        is_outgoing: outbound,
        label_ids: BTreeSet::from([label]),
        attachments: Vec::new(),
        rfc_message_id: header_id(row, "messageIdHeader"),
        in_reply_to: header_id(row, "inReplyTo"),
        references,
        category: None,
        is_important: false,
        focus_override: None,
        invitation: None,
        read_receipt: None,
    })
}

/// Maps `GET /messages/:id` (with `attachmentContent=false`) to a full message.
pub fn message_from_detail(account: &Account, v: &Value, labels: &[Label]) -> Option<Message> {
    let row = v.get("message")?;
    let mut message = message_from_row(account, row, labels)?;
    let body = v.get("body");
    let text = body.and_then(|b| b.get("textBody")).and_then(Value::as_str).map(str::to_owned);
    let html = body.and_then(|b| b.get("htmlBody")).and_then(Value::as_str).filter(|h| !h.trim().is_empty()).map(str::to_owned);
    if message.snippet.is_empty() {
        let source = text.clone().or_else(|| html.as_deref().map(overlook_core::sanitize::html_to_text)).unwrap_or_default();
        message.snippet = clean_snippet(&source, 160);
    }
    // A message with neither part still counts as downloaded.
    message.body = Body { text: Some(text.unwrap_or_default()), html };
    for (n, a) in v.get("attachments").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let Some(aid) = a.get("id").and_then(Value::as_str) else { continue };
        message.attachments.push(Attachment {
            id: AttachmentId(format!("{}:att-{n}", message.id.0)),
            message_id: message.id.clone(),
            filename: a.get("filename").and_then(Value::as_str).filter(|f| !f.trim().is_empty()).unwrap_or("attachment").to_owned(),
            mime_type: a.get("type").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("application/octet-stream").to_owned(),
            size_bytes: a.get("size").and_then(Value::as_u64).unwrap_or(0),
            local_path: None,
            provider_id: Some(ProviderId(aid.to_owned())),
            content_id: a.get("contentId").and_then(Value::as_str).map(|c| c.trim().trim_matches(['<', '>']).to_owned()).filter(|c| !c.is_empty()),
        });
    }
    Some(message)
}

/// The sync position Overlook keeps for a Mailflare account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The change feed's opaque cursor.
    pub cursor: String,
    /// `createdAt` (ms) of the newest message seen, so later rows that are older are
    /// state changes rather than new mail to download.
    pub newest: i64,
}

impl Checkpoint {
    pub fn encode(&self) -> String {
        serde_json::to_string(&serde_json::json!({"v": 1, "cursor": self.cursor, "newest": self.newest})).unwrap_or_default()
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(raw).ok()?;
        if v.get("v").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        Some(Self { cursor: v.get("cursor")?.as_str()?.to_owned(), newest: v.get("newest").and_then(Value::as_i64).unwrap_or(0) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account() -> Account {
        Account { id: AccountId::from("mailflare:me@example.com"), provider: ProviderKind::Mailflare, display_name: "Me".into(), email: "me@example.com".into(), created_at: 0 }
    }

    fn row(status: &str, direction: &str, folder: Option<&str>) -> Value {
        json!({"id":"msg_1","mailboxId":"mbx_1","direction":direction,"folderId":folder,"fromAddr":"Ada Lovelace <ada@corp.io>","toAddr":"me@example.com, \"Doe, Jane\" <jane@example.com>","ccAddr":null,"bccAddr":null,
            "subject":"Report","snippet":"See  attached","status":status,"read":false,"starred":true,"createdAt":"2026-12-03T10:00:00.000Z","updatedAt":"2026-12-03T10:05:12.345Z",
            "messageIdHeader":"<abc@mail.example>","inReplyTo":"<parent@corp.io>","references":"<root@corp.io> <parent@corp.io>"})
    }

    fn folders() -> Vec<Value> {
        vec![json!({"id":"fld_a","name":"Clients","parentId":null}), json!({"id":"fld_b","name":"Acme","parentId":"fld_a"}), json!({"id":"fld_c","name":"Loop","parentId":"fld_c"})]
    }

    #[test]
    fn folders_become_system_and_nested_user_labels() {
        let labels = labels(&account().id, &folders());
        let names: Vec<(&str, LabelKind)> = labels.iter().map(|l| (l.name.as_str(), l.kind)).collect();
        assert_eq!(names[..5], [("Inbox", LabelKind::Inbox), ("Sent", LabelKind::Sent), ("Archive", LabelKind::Archive), ("Spam", LabelKind::Spam), ("Trash", LabelKind::Trash)]);
        assert!(names.contains(&("Clients/Acme", LabelKind::User)));
        assert!(names.contains(&("Loop", LabelKind::User)));
        let acme = labels.iter().find(|l| l.name == "Clients/Acme").unwrap();
        assert_eq!(acme.id.0, "mailflare:me@example.com:fld_b");
        assert_eq!(acme.provider_id, Some(ProviderId::from("fld_b")));
        assert_eq!(labels.iter().find(|l| l.kind == LabelKind::Archive).unwrap().provider_id, Some(ProviderId::from("archived")));
    }

    #[test]
    fn status_and_direction_pick_one_folder() {
        assert_eq!(folder_key(&row("received", "inbound", None)).as_deref(), Some("inbox"));
        assert_eq!(folder_key(&row("received", "inbound", Some("fld_a"))).as_deref(), Some("fld_a"));
        assert_eq!(folder_key(&row("received", "outbound", None)).as_deref(), Some("inbox"));
        assert_eq!(folder_key(&row("sent", "outbound", None)).as_deref(), Some("sent"));
        assert_eq!(folder_key(&row("archived", "inbound", None)).as_deref(), Some("archived"));
        assert_eq!(folder_key(&row("trash", "inbound", Some("fld_a"))).as_deref(), Some("trash"));
        assert_eq!(folder_key(&row("spam", "inbound", None)).as_deref(), Some("spam"));
        for skipped in ["draft", "queued", "failed"] {
            assert_eq!(folder_key(&row(skipped, "outbound", None)), None);
        }
        assert_eq!(folder_key(&row("someday", "outbound", None)).as_deref(), Some("sent"));
    }

    #[test]
    fn rows_map_to_header_only_messages() {
        let account = account();
        let labels = labels(&account.id, &folders());
        let m = message_from_row(&account, &row("received", "inbound", Some("fld_b")), &labels).unwrap();
        assert_eq!(m.id.0, "mailflare:me@example.com:msg_1");
        assert_eq!(m.provider_id, Some(ProviderId::from("msg_1")));
        assert!(m.conversation_id.0.is_empty());
        assert_eq!(m.from, Address::named("Ada Lovelace", "ada@corp.io"));
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.to[1], Address::named("Doe, Jane", "jane@example.com"));
        assert_eq!(m.snippet, "See attached");
        assert_eq!(m.date, 1_796_292_000_000);
        assert!(!m.is_read && m.is_starred && !m.is_outgoing);
        assert!(!m.body.is_cached());
        assert_eq!(m.label_ids, BTreeSet::from([LabelId::from("mailflare:me@example.com:fld_b")]));
        assert_eq!(m.rfc_message_id.as_deref(), Some("<abc@mail.example>"));
        assert_eq!(m.in_reply_to.as_deref(), Some("<parent@corp.io>"));
        assert_eq!(m.references, vec!["<root@corp.io>".to_owned(), "<parent@corp.io>".to_owned()]);
        let sent = message_from_row(&account, &row("sent", "outbound", None), &labels).unwrap();
        assert!(sent.is_read && sent.is_outgoing);
        assert!(message_from_row(&account, &row("draft", "outbound", None), &labels).is_none());
    }

    #[test]
    fn details_carry_bodies_and_attachments() {
        let account = account();
        let labels = labels(&account.id, &[]);
        let v = json!({"message": row("received", "inbound", None), "body": {"textBody": "Hello", "htmlBody": "<p>Hello <img src=\"cid:logo\"></p>"},
            "attachments": [{"id":"att_1","messageId":"msg_1","filename":"a.pdf","type":"application/pdf","size":1234,"disposition":"attachment","contentId":null},
                            {"id":"att_2","messageId":"msg_1","filename":"logo.png","type":"image/png","size":10,"disposition":"inline","contentId":"<logo>"}]});
        let m = message_from_detail(&account, &v, &labels).unwrap();
        assert_eq!(m.body.text.as_deref(), Some("Hello"));
        assert!(m.body.html.as_deref().unwrap().contains("cid:logo"));
        assert_eq!(m.attachments.len(), 2);
        assert_eq!(m.attachments[0].provider_id, Some(ProviderId::from("att_1")));
        assert_eq!(m.attachments[0].content_id, None);
        assert_eq!(m.attachments[1].content_id.as_deref(), Some("logo"));
        assert!(m.attachments[1].is_inline_image());
    }

    #[test]
    fn checkpoints_round_trip_and_reject_foreign_text() {
        let cp = Checkpoint { cursor: "eyJ2IjoxfQ".into(), newest: 42 };
        assert_eq!(Checkpoint::decode(&cp.encode()), Some(cp));
        assert_eq!(Checkpoint::decode("12345"), None);
        assert_eq!(Checkpoint::decode(r#"{"v":2,"cursor":"x"}"#), None);
    }
}
