//! JSON payloads for `POST /send` and `POST|PATCH /drafts`, taken from the RFC 822 bytes
//! Aturmail builds for every provider, so formatting, signatures and quotes match.
//!
//! Mailflare takes fields rather than MIME: recipients as header strings, a text and an HTML
//! body, and attachments as base64. Cloudflare picks the outgoing `Message-ID`.

use crate::ProviderError;
use base64::Engine;
use mail_parser::{MimeHeaders, PartType};
use overlook_core::Address;
use serde_json::{json, Value};

/// Server limits on `POST /send`.
pub const MAX_ATTACHMENTS: usize = 10;
pub const MAX_RECIPIENTS: usize = 50;
const MAX_TO_CHARS: usize = 500;
const MAX_COPY_CHARS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    /// Set on an image the HTML refers to with `cid:`. Mailflare has no field for it, so it
    /// goes as an ordinary attachment.
    pub content_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutgoingPayload {
    /// The address in the From header, which the sender chose among the mailbox's.
    pub from: Option<String>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
}

fn addresses(list: Option<&mail_parser::Address<'_>>) -> Vec<Address> {
    list.into_iter()
        .flat_map(|l| l.iter())
        .filter_map(|a| {
            let email = a.address.as_deref()?.trim();
            (!email.is_empty()).then(|| Address::new(a.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned), email))
        })
        .collect()
}

fn header_ids(raw: Option<&str>) -> Option<String> {
    let ids: Vec<&str> = raw?.split_whitespace().filter(|s| s.len() > 2).collect();
    (!ids.is_empty()).then(|| ids.join(" "))
}

/// Joins addresses as one header value.
pub fn header_list(list: &[Address]) -> String {
    list.iter().map(Address::to_header).collect::<Vec<_>>().join(", ")
}

impl OutgoingPayload {
    pub fn from_raw(raw: &[u8]) -> Result<Self, ProviderError> {
        let parsed = mail_parser::MessageParser::default().parse(raw).ok_or_else(|| ProviderError::Rejected("Aturmail couldn't read the message it built".into()))?;
        let text = parsed.text_bodies().find_map(|p| match &p.body {
            PartType::Text(t) => Some(t.to_string()),
            _ => None,
        });
        let html = parsed.html_bodies().find_map(|p| match &p.body {
            PartType::Html(h) => Some(h.to_string()),
            _ => None,
        });
        let attachments = parsed
            .attachments()
            .map(|part| {
                let mime_type = part.content_type().map(|ct| match ct.subtype() {
                    Some(sub) => format!("{}/{}", ct.ctype(), sub),
                    None => ct.ctype().to_owned(),
                });
                OutgoingAttachment {
                    filename: part.attachment_name().map(str::to_owned).filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "attachment".into()),
                    mime_type: mime_type.unwrap_or_else(|| "application/octet-stream".into()).to_ascii_lowercase(),
                    bytes: part.contents().to_vec(),
                    content_id: part.content_id().map(|c| c.trim_matches(['<', '>']).to_owned()),
                }
            })
            .collect();
        Ok(Self {
            from: addresses(parsed.from()).into_iter().next().map(|a| a.email),
            to: addresses(parsed.to()),
            cc: addresses(parsed.cc()),
            bcc: addresses(parsed.bcc()),
            subject: parsed.subject().unwrap_or_default().to_owned(),
            text,
            html,
            attachments,
            in_reply_to: header_ids(parsed.header_raw("In-Reply-To")),
            references: header_ids(parsed.header_raw("References")),
        })
    }

    pub fn recipient_count(&self) -> usize {
        self.to.len() + self.cc.len() + self.bcc.len()
    }

    /// Why the server would refuse this as a send, in words for the Outbox.
    pub fn send_problem(&self) -> Option<String> {
        if self.to.is_empty() {
            return Some("Mailflare needs at least one address in To.".into());
        }
        if self.recipient_count() > MAX_RECIPIENTS {
            return Some(format!("Mailflare sends to at most {MAX_RECIPIENTS} recipients at once."));
        }
        if header_list(&self.to).chars().count() > MAX_TO_CHARS {
            return Some("The To line is too long for Mailflare; move some recipients to Cc or Bcc.".into());
        }
        if header_list(&self.cc).chars().count() > MAX_COPY_CHARS || header_list(&self.bcc).chars().count() > MAX_COPY_CHARS {
            return Some("The Cc or Bcc line is too long for Mailflare.".into());
        }
        if self.attachments.len() > MAX_ATTACHMENTS {
            return Some(format!("Mailflare sends at most {MAX_ATTACHMENTS} attachments with one message."));
        }
        None
    }

    fn attachments_json(&self) -> Value {
        let b64 = base64::engine::general_purpose::STANDARD;
        Value::Array(self.attachments.iter().map(|a| json!({"filename": a.filename, "type": a.mime_type, "contentBase64": b64.encode(&a.bytes)})).collect())
    }

    /// `POST /send`. The server requires a subject; an empty one goes as a single space.
    pub fn send_json(&self, mailbox_id: &str, from: &str) -> Value {
        let mut body = json!({
            "mailboxId": mailbox_id,
            "from": from,
            "to": header_list(&self.to),
            "subject": if self.subject.trim().is_empty() { " ".to_owned() } else { self.subject.clone() },
        });
        if !self.cc.is_empty() {
            body["cc"] = json!(header_list(&self.cc));
        }
        if !self.bcc.is_empty() {
            body["bcc"] = json!(header_list(&self.bcc));
        }
        self.common(&mut body);
        if !self.attachments.is_empty() {
            body["attachments"] = self.attachments_json();
        }
        body
    }

    /// `POST /drafts` and `PATCH /drafts/:id`: every field, so an edit that cleared one
    /// clears it on the server too, and attachments always replace the stored ones.
    pub fn draft_json(&self, mailbox_id: &str, from: &str) -> Value {
        let mut body = json!({
            "mailboxId": mailbox_id,
            "from": from,
            "to": header_list(&self.to),
            "cc": header_list(&self.cc),
            "bcc": header_list(&self.bcc),
            "subject": self.subject,
            "text": self.text.clone().unwrap_or_default(),
        });
        self.common(&mut body);
        body["attachments"] = self.attachments_json();
        body
    }

    fn common(&self, body: &mut Value) {
        if let Some(text) = &self.text {
            body["text"] = json!(text);
        }
        if let Some(html) = &self.html {
            body["html"] = json!(html);
        }
        if let Some(id) = &self.in_reply_to {
            body["inReplyTo"] = json!(id);
        }
        if let Some(refs) = &self.references {
            body["references"] = json!(refs);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use overlook_core::*;

    fn account() -> Account {
        Account { id: AccountId::from("mailflare:me@example.com"), provider: ProviderKind::Mailflare, display_name: "Me".into(), email: "me@example.com".into(), created_at: 0 }
    }

    #[test]
    fn built_messages_come_apart_into_fields() {
        let dir = tempdir();
        let file = dir.join("report.pdf");
        std::fs::write(&file, b"%PDF-1.4 synthetic").unwrap();
        let mut draft = Draft::new(AccountId::from("mailflare:me@example.com"), DraftKind::Reply, 0);
        draft.to = vec![Address::named("Ada", "ada@corp.io")];
        draft.cc = vec![Address::new(None, "carol@corp.io".to_owned())];
        draft.bcc = vec![Address::new(None, "dave@corp.io".to_owned())];
        draft.subject = "Re: Report".into();
        draft.body_text = "Thanks **a lot**".into();
        draft.body_html = Some("<p>Thanks <strong>a lot</strong></p>".into());
        draft.attachments.push(DraftAttachment { id: AttachmentId::from("a1"), filename: "report.pdf".into(), mime_type: "application/pdf".into(), size_bytes: 18, local_path: file.to_string_lossy().into_owned(), content_id: None });
        let mut original = crate::sample::sent_message_with_font(&account(), &Draft::new(AccountId::from("x"), DraftKind::New, 0), None, &ProviderId::from("msg_0"), "<parent@corp.io>", None, 0, None);
        original.in_reply_to = Some("<root@corp.io>".into());
        let raw = crate::outgoing::build_gmail_raw_with_font(&account(), &draft, Some(&original), "<draft@overlook>", None).unwrap();
        let p = OutgoingPayload::from_raw(&raw).unwrap();
        assert_eq!(header_list(&p.to), "Ada <ada@corp.io>");
        assert_eq!(header_list(&p.cc), "carol@corp.io");
        assert_eq!(header_list(&p.bcc), "dave@corp.io");
        assert_eq!(p.subject, "Re: Report");
        assert!(p.text.as_deref().unwrap().contains("Thanks"));
        assert!(p.html.as_deref().unwrap().contains("<strong>a lot</strong>"));
        assert_eq!(p.attachments.len(), 1);
        assert_eq!((p.attachments[0].filename.as_str(), p.attachments[0].mime_type.as_str()), ("report.pdf", "application/pdf"));
        assert_eq!(p.attachments[0].bytes, b"%PDF-1.4 synthetic");
        assert_eq!(p.in_reply_to.as_deref(), Some("<parent@corp.io>"));
        assert_eq!(p.references.as_deref(), Some("<root@corp.io> <parent@corp.io>"));
        let json = p.send_json("mbx_1", "me@example.com");
        assert_eq!(json["from"], "me@example.com");
        assert_eq!(json["inReplyTo"], "<parent@corp.io>");
        assert_eq!(json["attachments"][0]["contentBase64"], base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 synthetic"));
        assert_eq!(p.send_problem(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn limits_are_checked_before_sending() {
        let mut p = OutgoingPayload::default();
        assert!(p.send_problem().unwrap().contains("To"));
        p.to = (0..51).map(|i| Address::new(None, format!("p{i}@x.io"))).collect();
        assert!(p.send_problem().unwrap().contains("50"));
        p.to.truncate(1);
        p.attachments = (0..11).map(|i| OutgoingAttachment { filename: format!("{i}"), mime_type: "text/plain".into(), bytes: vec![], content_id: None }).collect();
        assert!(p.send_problem().unwrap().contains("10"));
        p.attachments.clear();
        assert_eq!(p.send_json("m", "f")["subject"], " ");
        let draft = p.draft_json("m", "f");
        assert_eq!(draft["cc"], "");
        assert_eq!(draft["attachments"], json!([]));
    }

    fn tempdir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("overlook-mailflare-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
