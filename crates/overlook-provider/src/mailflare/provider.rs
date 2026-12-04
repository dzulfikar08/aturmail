//! `MailProvider` for one Mailflare mailbox.

use super::api::{ApiError, MailflareClient};
use super::mapping::{self, created_at, folder_key, local_label_id, local_message_id, message_from_detail, message_from_row, remote_id, Checkpoint};
use super::payload::OutgoingPayload;
use crate::{draft_message_id, folder_name_problem, AppliedChanges, BoxFuture, MailProvider, MailboxSnapshot, ProviderError, RemoteChanges, RenamedFolder, SendContext, SendOutcome, SentReceipt};
use overlook_core::*;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tracing::info;

/// Change-feed and list page size (the server's maximum).
const PAGE: usize = 500;
/// Bodies queued for download after the first sync: the newest messages.
pub const INITIAL_BODIES: usize = 500;
/// New messages after which the catch-up stops queueing bodies one by one.
const CATCH_UP_BODIES: usize = 500;

pub struct MailflareProvider {
    client: Arc<MailflareClient>,
    settings: MailflareSettings,
    initial_bodies: usize,
}

/// Where a move sends messages.
enum Destination {
    /// One of `inbox`, `spam`, `trash`, `archived`.
    System(&'static str),
    Folder(String),
}

fn storage_label_kind(labels: &[Label], id: &LabelId) -> Option<(LabelKind, Option<String>)> {
    labels.iter().find(|l| &l.id == id).map(|l| (l.kind, l.provider_id.as_ref().map(|p| p.0.clone())))
}

/// Whether a stored message sits in some folder other than the Inbox and Archive: a user
/// folder, Trash, Spam or Sent. Used to tell what an Archive or a removed label should do,
/// as the store applies both changes locally before they replay here.
fn filed_elsewhere(message: &Message, labels: &[Label]) -> bool {
    message.label_ids.iter().any(|id| matches!(storage_label_kind(labels, id), Some((LabelKind::User | LabelKind::Trash | LabelKind::Spam | LabelKind::Sent, _))))
}

impl MailflareProvider {
    pub fn new(client: Arc<MailflareClient>, settings: MailflareSettings) -> Self {
        Self { client, settings, initial_bodies: INITIAL_BODIES }
    }

    /// The address a message goes out from: the one it was written from when this mailbox
    /// may send as it, otherwise the account's. With no send-as list (accounts added before
    /// it was kept) the server decides. `Err` names an address the server no longer offers.
    fn sender(&self, account_email: &str, written_from: Option<&str>) -> Result<String, String> {
        let Some(from) = written_from.map(str::trim).filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case(account_email)) else {
            return Ok(account_email.to_owned());
        };
        if self.settings.send_as.is_empty() || self.settings.send_as.iter().any(|a| a.eq_ignore_ascii_case(from)) {
            Ok(from.to_ascii_lowercase())
        } else {
            Err(format!("This Mailflare mailbox can no longer send as {from}. Choose another address in From."))
        }
    }

    pub fn client(&self) -> &Arc<MailflareClient> {
        &self.client
    }

    pub fn settings(&self) -> &MailflareSettings {
        &self.settings
    }

    fn labels(&self, account: &Account) -> Result<Vec<Label>, ProviderError> {
        let folders = self.folders()?;
        Ok(mapping::labels(&account.id, &folders))
    }

    fn folders(&self) -> Result<Vec<Value>, ProviderError> {
        let v = self.client.get("folders", &[("mailboxId", &self.settings.mailbox_id)])?;
        Ok(v.get("folders").and_then(Value::as_array).cloned().unwrap_or_default())
    }

    /// Pages the change feed from `cursor` (the beginning when `None`) to its end. Returns
    /// the changed rows (later versions replace earlier ones), the deleted ids and the cursor.
    fn changes_since(&self, cursor: Option<&str>) -> Result<(Vec<Value>, BTreeSet<String>, String), ProviderError> {
        let mut rows: Vec<Value> = Vec::new();
        let mut position: HashMap<String, usize> = HashMap::new();
        let mut deleted = BTreeSet::new();
        let mut cursor = cursor.map(str::to_owned);
        let mut seen = HashSet::new();
        let limit = PAGE.to_string();
        loop {
            let mut query = vec![("mailboxId", self.settings.mailbox_id.as_str()), ("limit", limit.as_str())];
            if let Some(c) = cursor.as_deref() {
                query.push(("cursor", c));
            }
            let v = match self.client.get("changes", &query) {
                Ok(v) => v,
                Err(ApiError::BadRequest(_)) if cursor.is_some() => return Err(ProviderError::CheckpointExpired),
                Err(e) => return Err(e.into()),
            };
            for row in v.get("changed").and_then(Value::as_array).into_iter().flatten() {
                let Some(id) = row.get("id").and_then(Value::as_str) else { continue };
                deleted.remove(id);
                match position.get(id) {
                    Some(&i) => rows[i] = row.clone(),
                    None => {
                        position.insert(id.to_owned(), rows.len());
                        rows.push(row.clone());
                    }
                }
            }
            for id in v.get("deleted").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                deleted.insert(id.to_owned());
            }
            let next = v.get("cursor").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| ProviderError::Temporary("Mailflare sent a change page without a cursor".into()))?;
            let more = v.get("hasMore").and_then(Value::as_bool).unwrap_or(false);
            if more && !seen.insert(next.clone()) {
                return Err(ProviderError::Temporary("Mailflare repeated a change page".into()));
            }
            cursor = Some(next);
            if !more {
                break;
            }
        }
        // A row deleted after its last change is gone; one changed after a delete can't be.
        rows.retain(|r| r.get("id").and_then(Value::as_str).is_none_or(|id| !deleted.contains(id)));
        Ok((rows, deleted, cursor.unwrap_or_default()))
    }

    /// Every row of a server folder view (`inbox`, `drafts`, `trash`, …), newest first.
    fn list_folder(&self, folder: &str) -> Result<Vec<Value>, ProviderError> {
        let mut out = Vec::new();
        let mut before: Option<(String, String)> = None;
        let mut seen = HashSet::new();
        let limit = PAGE.to_string();
        loop {
            let mut query = vec![("mailboxId", self.settings.mailbox_id.as_str()), ("folder", folder), ("limit", limit.as_str())];
            if let Some((at, id)) = &before {
                query.push(("before", at.as_str()));
                query.push(("beforeId", id.as_str()));
            }
            let v = self.client.get("messages", &query)?;
            let rows = v.get("messages").and_then(Value::as_array).ok_or_else(|| ProviderError::Temporary("Mailflare sent an invalid message list".into()))?;
            out.extend(rows.iter().cloned());
            let next = v.get("nextCursor").filter(|c| !c.is_null()).and_then(|c| Some((c.get("before")?.as_str()?.to_owned(), c.get("beforeId")?.as_str()?.to_owned())));
            match next {
                Some(n) if rows.is_empty() || !seen.insert(n.clone()) => return Err(ProviderError::Temporary("Mailflare repeated a message page".into())),
                Some(n) => before = Some(n),
                None => break,
            }
        }
        Ok(out)
    }

    /// `GET /messages/:id` without attachment content. `None` when it is gone.
    fn detail(&self, id: &str) -> Result<Option<Value>, ProviderError> {
        match self.client.get(&format!("messages/{}", enc(id)), &[("attachmentContent", "false")]) {
            Ok(v) => Ok(Some(v)),
            Err(ApiError::NotFound) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn full_message(&self, account: &Account, id: &str, labels: &[Label]) -> Result<Option<Message>, ProviderError> {
        let Some(v) = self.detail(id)? else { return Ok(None) };
        let Some(mut message) = message_from_detail(account, &v, labels) else { return Ok(None) };
        // Invitations arrive as a text/calendar attachment.
        let calendar = message.attachments.iter().find(|a| a.mime_type.starts_with("text/calendar") || a.mime_type.starts_with("application/ics") || a.filename.to_ascii_lowercase().ends_with(".ics")).and_then(|a| a.provider_id.clone());
        if let Some(aid) = calendar {
            if let Ok(bytes) = self.client.get_bytes(&format!("attachments/{}", enc(&aid.0)), &[]) {
                message.invitation = overlook_core::ics::parse_invitation(&String::from_utf8_lossy(&bytes));
            }
        }
        Ok(Some(message))
    }

    fn move_one(&self, id: &str, destination: &Destination) -> Result<(), ProviderError> {
        let body = match destination {
            Destination::System(folder) => json!({ "folder": folder }),
            Destination::Folder(folder) => json!({ "folderId": folder }),
        };
        ok_if_gone(self.client.post(&format!("messages/{}/move", enc(id)), &body))
    }

    fn delete_one(&self, id: &str) -> Result<(), ProviderError> {
        ok_if_gone(self.client.delete(&format!("messages/{}", enc(id))))
    }

    fn destination(labels: &[Label], label_id: &LabelId) -> Result<Destination, ProviderError> {
        match storage_label_kind(labels, label_id) {
            Some((LabelKind::Inbox, _)) => Ok(Destination::System("inbox")),
            Some((LabelKind::Archive, _)) => Ok(Destination::System("archived")),
            Some((LabelKind::Trash, _)) => Ok(Destination::System("trash")),
            Some((LabelKind::Spam, _)) => Ok(Destination::System("spam")),
            Some((LabelKind::User, Some(folder))) => Ok(Destination::Folder(folder)),
            Some((LabelKind::Sent, _)) => Err(ProviderError::Rejected("Mail can't be moved into Sent".into())),
            _ => Err(ProviderError::Rejected("that folder no longer exists".into())),
        }
    }

    /// The current version of a draft: its row's `updatedAt`. `None` when it is gone or is
    /// no longer a draft.
    fn draft_revision(&self, id: &str) -> Result<Option<String>, ProviderError> {
        let Some(v) = self.detail(id)? else { return Ok(None) };
        let row = v.get("message");
        if row.and_then(|r| r.get("status")).and_then(Value::as_str) != Some("draft") {
            return Ok(None);
        }
        Ok(row.and_then(|r| r.get("updatedAt")).and_then(Value::as_str).map(str::to_owned))
    }

    fn remote_draft(&self, id: &str) -> Result<RemoteDraft, ProviderError> {
        let revision = self.draft_revision(id)?.ok_or_else(|| ProviderError::Temporary("the saved draft vanished from the server".into()))?;
        Ok(RemoteDraft { id: ProviderId(id.to_owned()), revision, thread_id: None })
    }

    fn sent_label(account: &Account, labels: &[Label]) -> LabelId {
        labels.iter().find(|l| l.kind == LabelKind::Sent).map(|l| l.id.clone()).unwrap_or_else(|| local_label_id(&account.id, "sent"))
    }

    /// Paths of `label` and the folders inside it after it is renamed or moved to `path`.
    fn renamed(label: &Label, path: &str, labels: &[Label]) -> Vec<RenamedFolder> {
        let prefix = format!("{}/", label.name);
        let mut out = vec![RenamedFolder { old: label.clone(), new: Label { name: path.to_owned(), ..label.clone() } }];
        for child in labels.iter().filter(|l| l.kind == LabelKind::User && l.id != label.id && l.name.starts_with(&prefix)) {
            out.push(RenamedFolder { old: child.clone(), new: Label { name: format!("{path}/{}", &child.name[prefix.len()..]), ..child.clone() } });
        }
        out
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// A change to something already gone is done.
fn ok_if_gone(result: Result<Value, ApiError>) -> Result<(), ProviderError> {
    match result {
        Ok(_) | Err(ApiError::NotFound) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn own_folder<'a>(label: &'a Label, verb: &str) -> Result<&'a str, ProviderError> {
    label.provider_id.as_ref().filter(|_| label.kind == LabelKind::User).map(|p| p.0.as_str()).ok_or_else(|| ProviderError::Rejected(format!("only your own folders can be {verb}")))
}

fn folder_conflict(name: &str) -> impl FnOnce(ApiError) -> ProviderError + '_ {
    move |e| match e {
        ApiError::Conflict(_) => ProviderError::Rejected(format!("There is already a folder called “{name}”. Mailflare folder names must be unique in a mailbox.")),
        other => other.into(),
    }
}

/// The newest message ids first, the Inbox's ahead of the rest.
fn wanted_order(mut rows: Vec<(bool, i64, String)>) -> Vec<ProviderId> {
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    rows.into_iter().map(|(_, _, id)| ProviderId(id)).collect()
}

impl MailProvider for MailflareProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mailflare
    }

    fn supports_drafts(&self) -> bool {
        true
    }

    fn list_drafts(&self, _account: &Account) -> BoxFuture<'_, Result<Vec<RemoteDraft>, ProviderError>> {
        Box::pin(async move {
            let rows = self.list_folder("drafts")?;
            rows.iter()
                .map(|r| {
                    let id = r.get("id").and_then(Value::as_str);
                    let revision = r.get("updatedAt").and_then(Value::as_str);
                    match (id, revision) {
                        (Some(id), Some(revision)) => Ok(RemoteDraft { id: ProviderId(id.to_owned()), revision: revision.to_owned(), thread_id: None }),
                        _ => Err(ProviderError::Temporary("Mailflare listed a draft without its id or version".into())),
                    }
                })
                .collect()
        })
    }

    fn fetch_draft(&self, _account: &Account, remote: &RemoteDraft) -> BoxFuture<'_, Result<Option<Vec<u8>>, ProviderError>> {
        let remote = remote.clone();
        Box::pin(async move {
            if self.draft_revision(&remote.id.0)?.as_deref() != Some(remote.revision.as_str()) {
                return Ok(None);
            }
            match self.client.get_bytes(&format!("messages/{}/raw", enc(&remote.id.0)), &[]) {
                Ok(raw) => Ok(Some(raw)),
                Err(ApiError::NotFound) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
    }

    /// Mailflare keeps its own Message-ID for drafts, so a create whose reply was lost can't
    /// be found again by `message_id`; it is created again (a duplicate draft at worst).
    fn put_draft(&self, account: &Account, remote: Option<&RemoteDraft>, raw: &[u8], _message_id: &str, _thread_id: Option<&str>) -> BoxFuture<'_, Result<Option<RemoteDraft>, ProviderError>> {
        let remote = remote.cloned();
        let raw = raw.to_vec();
        let account_email = account.email.clone();
        Box::pin(async move {
            let payload = OutgoingPayload::from_raw(&raw)?;
            // A draft keeps an address the mailbox no longer offers; sending it says so.
            let from = self.sender(&account_email, payload.from.as_deref()).unwrap_or(account_email);
            let body = payload.draft_json(&self.settings.mailbox_id, &from);
            let id = match &remote {
                Some(remote) => {
                    if self.draft_revision(&remote.id.0)?.as_deref() != Some(remote.revision.as_str()) {
                        return Ok(None);
                    }
                    match self.client.patch(&format!("drafts/{}", enc(&remote.id.0)), &body) {
                        Ok(_) => remote.id.0.clone(),
                        Err(ApiError::NotFound) => return Ok(None),
                        Err(e) => return Err(e.into()),
                    }
                }
                None => {
                    let v = self.client.post("drafts", &body)?;
                    v.pointer("/draft/id").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| ProviderError::Temporary("Mailflare didn't return the new draft's id".into()))?
                }
            };
            self.remote_draft(&id).map(Some)
        })
    }

    fn delete_remote_draft(&self, _account: &Account, remote: &RemoteDraft) -> BoxFuture<'_, Result<(), ProviderError>> {
        let remote = remote.clone();
        Box::pin(async move {
            match self.draft_revision(&remote.id.0)? {
                None => return Ok(()),
                Some(current) if current != remote.revision => {
                    return Err(ProviderError::Temporary("A discarded draft changed on another device; it will be preserved on the next sync".into()));
                }
                Some(_) => {}
            }
            ok_if_gone(self.client.delete(&format!("drafts/{}", enc(&remote.id.0))))
        })
    }

    fn probe(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move { self.client.get("me", &[]).map(|_| ()).map_err(ProviderError::from) })
    }

    /// Lists the whole mailbox, header-only, from the start of the change feed, and queues
    /// the newest bodies. The feed's cursor at the end is where the next sync continues.
    fn fetch_snapshot(&self, account: &Account) -> BoxFuture<'_, Result<MailboxSnapshot, ProviderError>> {
        let account = account.clone();
        Box::pin(async move {
            let labels = self.labels(&account)?;
            let (rows, _deleted, cursor) = self.changes_since(None)?;
            let newest = rows.iter().map(created_at).max().unwrap_or(0);
            let messages: Vec<Message> = rows.iter().filter_map(|r| message_from_row(&account, r, &labels)).collect();
            let mut by_date: Vec<(i64, String)> = messages.iter().filter_map(|m| Some((m.date, m.provider_id.as_ref()?.0.clone()))).collect();
            by_date.sort_by(|a, b| b.0.cmp(&a.0));
            let message_ids = by_date.into_iter().take(self.initial_bodies).map(|(_, id)| ProviderId(id)).collect();
            info!("mailflare: {} messages listed for {}", messages.len(), account.email);
            Ok(MailboxSnapshot { labels, messages, message_ids, checkpoint: Some(Checkpoint { cursor, newest }.encode()) })
        })
    }

    fn fetch_changes(&self, account: &Account, checkpoint: &str) -> BoxFuture<'_, Result<RemoteChanges, ProviderError>> {
        let account = account.clone();
        let checkpoint = Checkpoint::decode(checkpoint);
        Box::pin(async move {
            let checkpoint = checkpoint.ok_or(ProviderError::CheckpointExpired)?;
            let labels = self.labels(&account)?;
            let (rows, tombstones, cursor) = self.changes_since(Some(&checkpoint.cursor))?;
            let mut changes = RemoteChanges { deleted: tombstones.iter().map(|id| local_message_id(&account.id, id)).collect(), ..Default::default() };
            let mut newest = checkpoint.newest;
            let mut wanted = Vec::new();
            for row in &rows {
                let created = created_at(row);
                newest = newest.max(created);
                match message_from_row(&account, row, &labels) {
                    Some(message) => {
                        if created > checkpoint.newest {
                            let inbox = folder_key(row).as_deref() == Some("inbox");
                            wanted.push((inbox, created, message.provider_id.clone().map(|p| p.0).unwrap_or_default()));
                        }
                        changes.upserts.push(message);
                    }
                    // Mail that became a draft or failed to send leaves the folders.
                    None if matches!(row.get("status").and_then(Value::as_str), Some("draft" | "failed")) => {
                        if let Some(id) = row.get("id").and_then(Value::as_str) {
                            changes.deleted.push(local_message_id(&account.id, id));
                        }
                    }
                    None => {}
                }
            }
            if !rows.is_empty() || !tombstones.is_empty() {
                info!("mailflare: {} changed, {} new, {} deleted for {}", rows.len(), wanted.len(), tombstones.len(), account.email);
            }
            let mut wanted = wanted_order(wanted);
            wanted.truncate(CATCH_UP_BODIES);
            changes.to_download = wanted;
            changes.labels = Some(labels);
            changes.checkpoint = Some(Checkpoint { cursor, newest }.encode());
            Ok(changes)
        })
    }

    fn fetch_messages(&self, account: &Account, ids: &[ProviderId], labels: &[Label]) -> BoxFuture<'_, Result<Vec<Message>, ProviderError>> {
        let account = account.clone();
        let ids: Vec<String> = ids.iter().map(|p| p.0.clone()).collect();
        let labels = labels.to_vec();
        Box::pin(async move {
            let labels = if labels.iter().any(|l| l.kind == LabelKind::Inbox) { labels } else { self.labels(&account)? };
            let mut out = Vec::with_capacity(ids.len());
            for id in &ids {
                if let Some(m) = self.full_message(&account, id, &labels)? {
                    out.push(m);
                }
            }
            Ok(out)
        })
    }

    fn apply(&self, account: &Account, op: &PendingOperation, messages: &[Message], labels: &[Label]) -> BoxFuture<'_, Result<AppliedChanges, ProviderError>> {
        let account = account.clone();
        let op = op.clone();
        let messages = messages.to_vec();
        let labels = labels.to_vec();
        Box::pin(async move {
            let ids = |list: &[Message]| -> Vec<String> { list.iter().filter_map(|m| remote_id(&account.id, m)).collect() };
            let move_all = |list: &[Message], destination: Destination| -> Result<(), ProviderError> {
                for id in ids(list) {
                    self.move_one(&id, &destination)?;
                }
                Ok(())
            };
            // Only the messages not filed in another folder since: "Move to" queues the move
            // and then an Archive of the same messages.
            let unfiled: Vec<Message> = messages.iter().filter(|m| !filed_elsewhere(m, &labels)).cloned().collect();
            match &op.kind {
                OperationKind::SetRead { read, .. } => {
                    for id in ids(&messages) {
                        ok_if_gone(self.client.post(&format!("messages/{}/read", enc(&id)), &json!({ "read": read })))?;
                    }
                }
                OperationKind::SetStarred { starred, .. } => {
                    for id in ids(&messages) {
                        ok_if_gone(self.client.post(&format!("messages/{}/star", enc(&id)), &json!({ "starred": starred })))?;
                    }
                }
                OperationKind::Archive { .. } => move_all(&unfiled, Destination::System("archived"))?,
                OperationKind::Trash { .. } => move_all(&messages, Destination::System("trash"))?,
                OperationKind::Untrash { .. } => move_all(&messages, Destination::System("inbox"))?,
                OperationKind::AddLabel { label_id, .. } => move_all(&messages, Self::destination(&labels, label_id)?)?,
                OperationKind::RemoveLabel { label_id, .. } => match storage_label_kind(&labels, label_id) {
                    // Out of the Inbox is Archive; out of anything else is back to the Inbox.
                    Some((LabelKind::Inbox, _)) => move_all(&unfiled, Destination::System("archived"))?,
                    Some((LabelKind::User | LabelKind::Archive | LabelKind::Trash | LabelKind::Spam, _)) => move_all(&unfiled, Destination::System("inbox"))?,
                    _ => {}
                },
                OperationKind::DeleteForever { message_ids, provider_ids, folder } => {
                    let mut targets: BTreeSet<String> = provider_ids.iter().map(|p| p.0.clone()).collect();
                    targets.extend(message_ids.iter().filter_map(|m| m.0.strip_prefix(&format!("{}:", account.id.0)).map(str::to_owned)));
                    if let Some(kind) = folder {
                        let view = match kind {
                            LabelKind::Trash => "trash",
                            LabelKind::Spam => "spam",
                            LabelKind::Archive => "archived",
                            LabelKind::Inbox => "inbox",
                            LabelKind::Sent => "sent",
                            _ => return Err(ProviderError::Rejected("this folder can't be emptied on Mailflare".into())),
                        };
                        targets.extend(self.list_folder(view)?.iter().filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_owned)));
                    }
                    for id in targets {
                        self.delete_one(&id)?;
                    }
                }
                OperationKind::SendDraft { .. } => return Err(ProviderError::Rejected("drafts are sent through the Outbox".into())),
                kind if kind.is_calendar() || kind.is_contact() => return Err(ProviderError::Rejected("Mailflare accounts have no calendar or contacts".into())),
                _ => {}
            }
            Ok(AppliedChanges::default())
        })
    }

    fn fetch_raw(&self, account: &Account, message: &Message) -> BoxFuture<'_, Result<Vec<u8>, ProviderError>> {
        let fallback = crate::message_to_raw(message);
        let id = remote_id(&account.id, message);
        Box::pin(async move {
            let Some(id) = id else { return Ok(fallback) };
            match self.client.get_bytes(&format!("messages/{}/raw", enc(&id)), &[]) {
                Ok(raw) if !raw.is_empty() => Ok(raw),
                Ok(_) | Err(ApiError::NotFound) => Ok(fallback),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn fetch_original(&self, account: &Account, message: &Message) -> BoxFuture<'_, Result<Vec<u8>, ProviderError>> {
        let id = remote_id(&account.id, message);
        Box::pin(async move {
            let id = id.ok_or_else(|| ProviderError::Rejected("this message has no Mailflare copy".into()))?;
            let raw = self.client.get_bytes(&format!("messages/{}/raw", enc(&id)), &[])?;
            if raw.is_empty() {
                return Err(ProviderError::Rejected("Mailflare didn’t send the message".into()));
            }
            Ok(raw)
        })
    }

    fn fetch_attachment(&self, _account: &Account, _message: &Message, attachment: &Attachment) -> BoxFuture<'_, Result<Vec<u8>, ProviderError>> {
        let id = attachment.provider_id.clone();
        Box::pin(async move {
            let id = id.ok_or_else(|| ProviderError::Rejected("this attachment has no Mailflare id".into()))?;
            Ok(self.client.get_bytes(&format!("attachments/{}", enc(&id.0)), &[])?)
        })
    }

    fn manages_folders(&self) -> bool {
        true
    }

    fn supports_delete_forever(&self) -> bool {
        true
    }

    fn create_folder(&self, account: &Account, name: &str, parent: Option<&Label>, labels: &[Label]) -> BoxFuture<'_, Result<Label, ProviderError>> {
        let account = account.clone();
        let name = name.trim().to_owned();
        let parent = parent.cloned();
        let order = 100 + labels.len() as i32;
        Box::pin(async move {
            if let Some(problem) = folder_name_problem(&name, "/") {
                return Err(ProviderError::Rejected(problem));
            }
            let parent_id = match &parent {
                Some(p) => Some(own_folder(p, "used as a parent").map_err(|_| ProviderError::Rejected("Mailflare folders can go only inside your own folders".into()))?.to_owned()),
                None => None,
            };
            let v = self.client.post("folders", &json!({ "mailboxId": self.settings.mailbox_id, "name": name, "parentId": parent_id })).map_err(folder_conflict(&name))?;
            let id = v.pointer("/folder/id").and_then(Value::as_str).ok_or_else(|| ProviderError::Temporary("Mailflare didn't return the new folder".into()))?;
            let path = match &parent {
                Some(p) => format!("{}/{name}", p.name),
                None => name.clone(),
            };
            Ok(Label { id: local_label_id(&account.id, id), account_id: account.id.clone(), kind: LabelKind::User, name: path, provider_id: Some(ProviderId(id.to_owned())), color: None, sort_order: order })
        })
    }

    fn rename_folder(&self, _account: &Account, label: &Label, name: &str, labels: &[Label]) -> BoxFuture<'_, Result<Vec<RenamedFolder>, ProviderError>> {
        let label = label.clone();
        let name = name.trim().to_owned();
        let labels = labels.to_vec();
        Box::pin(async move {
            if let Some(problem) = folder_name_problem(&name, "/") {
                return Err(ProviderError::Rejected(problem));
            }
            let id = own_folder(&label, "renamed")?;
            let path = match label.name.rsplit_once('/') {
                Some((parent, _)) => format!("{parent}/{name}"),
                None => name.clone(),
            };
            if path == label.name {
                return Ok(Vec::new());
            }
            self.client.patch(&format!("folders/{}", enc(id)), &json!({ "name": name })).map_err(folder_conflict(&name))?;
            Ok(Self::renamed(&label, &path, &labels))
        })
    }

    fn move_folder(&self, _account: &Account, label: &Label, parent: Option<&Label>, labels: &[Label]) -> BoxFuture<'_, Result<Vec<RenamedFolder>, ProviderError>> {
        let label = label.clone();
        let parent = parent.cloned();
        let labels = labels.to_vec();
        Box::pin(async move {
            let id = own_folder(&label, "moved")?;
            let leaf = label.name.rsplit('/').next().unwrap_or(&label.name).to_owned();
            let (parent_id, path) = match &parent {
                Some(p) if p.kind == LabelKind::User => (Some(own_folder(p, "used as a parent")?.to_owned()), format!("{}/{leaf}", p.name)),
                Some(p) if p.kind == LabelKind::Inbox => return Err(ProviderError::Rejected("Mailflare folders can't go inside the Inbox".into())),
                Some(_) => return Err(ProviderError::Rejected("Mailflare folders can go only inside your own folders".into())),
                None => (None, leaf.clone()),
            };
            if path == label.name {
                return Ok(Vec::new());
            }
            if path.starts_with(&format!("{}/", label.name)) {
                return Err(ProviderError::Rejected(format!("“{}” can’t go inside itself.", label.name)));
            }
            self.client.patch(&format!("folders/{}", enc(id)), &json!({ "parentId": parent_id }))?;
            Ok(Self::renamed(&label, &path, &labels))
        })
    }

    /// Mailflare puts the folder's messages back in the Inbox and its subfolders one level up.
    fn delete_folder(&self, _account: &Account, label: &Label) -> BoxFuture<'_, Result<(), ProviderError>> {
        let label = label.clone();
        Box::pin(async move {
            let id = own_folder(&label, "deleted")?;
            ok_if_gone(self.client.delete(&format!("folders/{}", enc(id))))
        })
    }

    fn send(&self, account: &Account, draft: &Draft, context: SendContext) -> BoxFuture<'_, Result<SentReceipt, ProviderError>> {
        let account = account.clone();
        let draft = draft.clone();
        Box::pin(async move {
            let rfc_id = draft_message_id(&draft);
            // The Gmail flavour keeps Bcc in the bytes, so the payload has every recipient.
            let raw = crate::outgoing::build_gmail_raw_with_font(&account, &draft, context.in_reply_to.as_ref(), &rfc_id, context.outgoing_font.as_ref()).map_err(ProviderError::Rejected)?;
            let payload = OutgoingPayload::from_raw(&raw)?;
            if let Some(problem) = payload.send_problem() {
                return Err(ProviderError::Rejected(problem));
            }
            let from = self.sender(&account.email, payload.from.as_deref()).map_err(ProviderError::Rejected)?;
            let response = match self.client.post("send", &payload.send_json(&self.settings.mailbox_id, &from)) {
                Ok(v) => v,
                // The request may have reached the server before the connection dropped.
                Err(ApiError::Transport(_)) => return Err(ProviderError::Uncertain),
                Err(e) => return Err(e.into()),
            };
            let id = response.get("messageId").and_then(Value::as_str).ok_or_else(|| ProviderError::Rejected("Mailflare did not return a message id".into()))?.to_owned();
            let sent_label = context.sent_label.clone().unwrap_or_else(|| Self::sent_label(&account, &context.labels));
            let mut message = match self.full_message(&account, &id, &context.labels) {
                Ok(Some(m)) => m,
                // Accepted but not readable right now: the Sent copy is built here.
                _ => crate::sample::sent_message_with_font(&account, &draft, context.in_reply_to.as_ref(), &ProviderId(id.clone()), &rfc_id, Some(&sent_label), overlook_core::time::now(), context.outgoing_font.as_ref()),
            };
            message.id = local_message_id(&account.id, &id);
            for (n, a) in message.attachments.iter_mut().enumerate() {
                a.message_id = message.id.clone();
                a.id = AttachmentId(format!("{}:att-{n}", message.id.0));
            }
            if message.conversation_id.0.is_empty() {
                message.conversation_id = context.in_reply_to.as_ref().map(|m| m.conversation_id.clone()).or_else(|| draft.conversation_id.clone()).unwrap_or_else(|| ConversationId(format!("{}:{id}", account.id.0)));
            }
            message.label_ids = BTreeSet::from([sent_label]);
            message.is_read = true;
            message.is_outgoing = true;
            // Cloudflare chose the Message-ID; the draft's own never went out.
            let rfc_message_id = message.rfc_message_id.clone().filter(|r| r != &rfc_id);
            message.rfc_message_id = rfc_message_id.clone();
            Ok(SentReceipt { provider_id: ProviderId(id), rfc_message_id, message })
        })
    }

    /// Mailflare can't be searched by the draft's Message-ID (Cloudflare picks its own), so
    /// a recent sent message with the same subject and recipients counts as this one. Without
    /// one the outcome is unknown, never "not delivered": that would send it again.
    fn reconcile_send(&self, _account: &Account, draft: &Draft) -> BoxFuture<'_, Result<SendOutcome, ProviderError>> {
        let draft = draft.clone();
        Box::pin(async move {
            let v = self.client.get("messages", &[("mailboxId", self.settings.mailbox_id.as_str()), ("direction", "outbound"), ("limit", "100")])?;
            let found = v.get("messages").and_then(Value::as_array).into_iter().flatten().find(|row| same_send(row, &draft)).and_then(|row| row.get("id").and_then(Value::as_str)).map(str::to_owned);
            Ok(match found {
                Some(id) => SendOutcome::Delivered(ProviderId(id)),
                None => SendOutcome::Unknown,
            })
        })
    }
}

/// Whether an outgoing row is the send of `draft`: sent (or on its way) after the draft was
/// queued, with the same subject and the same recipients.
pub(crate) fn same_send(row: &Value, draft: &Draft) -> bool {
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "sent" | "queued") {
        return false;
    }
    // A minute of slack for clocks that disagree.
    if created_at(row) < draft.updated_at - 60_000 {
        return false;
    }
    let subject = row.get("subject").and_then(Value::as_str).unwrap_or("").trim();
    if subject != draft.subject.trim() {
        return false;
    }
    let set = |list: Vec<Address>| list.into_iter().map(|a| a.email.trim().to_ascii_lowercase()).collect::<BTreeSet<_>>();
    let row_list = |key: &str| row.get(key).and_then(Value::as_str).map(Address::parse_list).unwrap_or_default();
    set(row_list("toAddr")) == set(draft.to.clone()) && set(row_list("ccAddr")) == set(draft.cc.clone())
}

#[cfg(test)]
impl MailflareProvider {
    pub(crate) fn with_initial_bodies(mut self, n: usize) -> Self {
        self.initial_bodies = n;
        self
    }
}
