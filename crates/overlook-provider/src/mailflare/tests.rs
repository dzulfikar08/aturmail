//! The Mailflare provider end to end against the in-process fake server.

use super::fake::{FakeMailflare, ADDRESS, ALIAS, API_KEY, MAILBOX};
use super::mapping::{local_label_id, local_message_id, Checkpoint};
use super::*;
use crate::{MailProvider, ProviderError, SendContext, SendOutcome};
use overlook_core::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn noop(_: *const ()) {}
    fn clone(p: *const ()) -> RawWaker {
        RawWaker::new(p, &VTABLE)
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut f = Box::pin(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn account() -> Account {
    Account { id: AccountId(format!("mailflare:{ADDRESS}")), provider: ProviderKind::Mailflare, display_name: "Me Myself".into(), email: ADDRESS.into(), created_at: 0 }
}

fn settings(server: &FakeMailflare) -> MailflareSettings {
    MailflareSettings { base_url: server.base_url(), mailbox_id: MAILBOX.into(), send_as: vec![ADDRESS.into()] }
}

fn provider(server: &FakeMailflare, key: &str) -> MailflareProvider {
    let client = Arc::new(MailflareClient::new(&server.base_url(), key).unwrap());
    MailflareProvider::new(client, settings(server))
}

fn seeded() -> FakeMailflare {
    let server = FakeMailflare::start();
    server.with(|s| {
        s.add_folder("fld_a", "Clients", None);
        s.add("msg_in1", "received", "inbound", 1, "First");
        s.add("msg_in2", "received", "inbound", 2, "Filed");
        s.set("msg_in2", "folderId", json!("fld_a"));
        s.add("msg_sent", "sent", "outbound", 3, "Answer");
        s.add("msg_draft", "draft", "outbound", 4, "Unfinished");
        s.add("msg_trash", "trash", "inbound", 5, "Junk mail");
    });
    server
}

fn label(labels: &[Label], kind: LabelKind) -> Label {
    labels.iter().find(|l| l.kind == kind).cloned().unwrap()
}

fn op(kind: OperationKind) -> PendingOperation {
    PendingOperation { id: OperationId::generate(), account_id: account().id, seq: 1, kind, state: OperationState::Pending, attempts: 0, last_error: None, created_at: 0, updated_at: 0 }
}

#[test]
fn setup_checks_the_server_and_lists_mailboxes() {
    let server = seeded();
    let client = MailflareClient::new(&server.base_url(), API_KEY).unwrap();
    let info = client.me().unwrap();
    assert!(info.missing_scopes().is_empty());
    let boxes = client.mailboxes().unwrap();
    assert_eq!(boxes.len(), 1);
    assert_eq!((boxes[0].id.as_str(), boxes[0].address.as_str(), boxes[0].display_name.as_deref()), (MAILBOX, ADDRESS, Some("Me Myself")));
    assert!(boxes[0].can_send());

    server.with(|s| s.capabilities.retain(|c| c != "draft-update"));
    let err = client.me().unwrap_err();
    assert!(matches!(&err, ProviderError::Rejected(m) if m.contains("Update your Mailflare server")), "{err:?}");

    let wrong = MailflareClient::new(&server.base_url(), "ep_wrong").unwrap();
    assert!(matches!(wrong.me(), Err(ProviderError::Rejected(m)) if m.contains("API key")));
    assert_eq!(block_on(provider(&server, "ep_wrong").probe()), Err(ProviderError::SignInRequired));
}

#[test]
fn snapshot_then_changes_then_operations() {
    let server = seeded();
    let p = provider(&server, API_KEY).with_initial_bodies(2);
    let account = account();

    let snapshot = block_on(p.fetch_snapshot(&account)).unwrap();
    let clients = snapshot.labels.iter().find(|l| l.name == "Clients").cloned().unwrap();
    assert_eq!(clients.kind, LabelKind::User);
    let ids: Vec<&str> = snapshot.messages.iter().map(|m| m.provider_id.as_ref().unwrap().0.as_str()).collect();
    assert_eq!(snapshot.messages.len(), 4, "drafts are not mail: {ids:?}");
    assert!(!ids.contains(&"msg_draft"));
    let filed = snapshot.messages.iter().find(|m| m.provider_id == Some(ProviderId::from("msg_in2"))).unwrap();
    assert_eq!(filed.label_ids.iter().collect::<Vec<_>>(), vec![&clients.id]);
    assert!(snapshot.messages.iter().all(|m| !m.body.is_cached()));
    // The newest two (Trash at 5, Sent at 3) are queued for bodies.
    assert_eq!(snapshot.message_ids, vec![ProviderId::from("msg_trash"), ProviderId::from("msg_sent")]);
    let checkpoint = snapshot.checkpoint.clone().unwrap();
    assert!(Checkpoint::decode(&checkpoint).is_some_and(|c| c.newest > 0));

    let full = block_on(p.fetch_messages(&account, &[ProviderId::from("msg_in1"), ProviderId::from("msg_gone")], &snapshot.labels)).unwrap();
    assert_eq!(full.len(), 1);
    assert_eq!(full[0].body.text.as_deref(), Some("Body of First"));
    assert_eq!(full[0].id, local_message_id(&account.id, "msg_in1"));

    // Elsewhere: new mail, a read flag, a permanent delete, a draft that was sent.
    server.with(|s| {
        s.add("msg_new", "received", "inbound", 10, "Brand new");
        s.set("msg_in1", "read", json!(true));
        s.remove("msg_trash");
    });
    let changes = block_on(p.fetch_changes(&account, &checkpoint)).unwrap();
    let upserted: Vec<&str> = changes.upserts.iter().map(|m| m.provider_id.as_ref().unwrap().0.as_str()).collect();
    assert!(upserted.contains(&"msg_new") && upserted.contains(&"msg_in1"), "{upserted:?}");
    assert!(changes.upserts.iter().find(|m| m.provider_id == Some(ProviderId::from("msg_in1"))).unwrap().is_read);
    assert_eq!(changes.deleted, vec![local_message_id(&account.id, "msg_trash")]);
    assert_eq!(changes.to_download, vec![ProviderId::from("msg_new")]);
    assert!(changes.labels.is_some());
    let checkpoint = changes.checkpoint.unwrap();
    // Nothing more since.
    let quiet = block_on(p.fetch_changes(&account, &checkpoint)).unwrap();
    assert!(quiet.upserts.is_empty() && quiet.deleted.is_empty() && quiet.to_download.is_empty());
    assert_eq!(block_on(p.fetch_changes(&account, r#"{"v":1,"cursor":"bogus","newest":0}"#)).unwrap_err(), ProviderError::CheckpointExpired);
    assert_eq!(block_on(p.fetch_changes(&account, "12345")).unwrap_err(), ProviderError::CheckpointExpired);

    // Operations, with the messages as the store holds them after the local change.
    let labels = snapshot.labels.clone();
    let inbox = label(&labels, LabelKind::Inbox);
    let mut in1 = full[0].clone();
    block_on(p.apply(&account, &op(OperationKind::SetRead { message_ids: vec![in1.id.clone()], read: false }), std::slice::from_ref(&in1), &labels)).unwrap();
    block_on(p.apply(&account, &op(OperationKind::SetStarred { message_ids: vec![in1.id.clone()], starred: true }), std::slice::from_ref(&in1), &labels)).unwrap();
    assert_eq!(server.with(|s| (s.row("msg_in1").unwrap()["read"].clone(), s.row("msg_in1").unwrap()["starred"].clone())), (json!(false), json!(true)));

    // "Move to Clients": the label, then an Archive of what was in the Inbox.
    in1.label_ids = [clients.id.clone()].into();
    block_on(p.apply(&account, &op(OperationKind::AddLabel { message_ids: vec![in1.id.clone()], label_id: clients.id.clone() }), std::slice::from_ref(&in1), &labels)).unwrap();
    block_on(p.apply(&account, &op(OperationKind::Archive { message_ids: vec![in1.id.clone()] }), std::slice::from_ref(&in1), &labels)).unwrap();
    assert_eq!(server.with(|s| s.row("msg_in1").unwrap()["folderId"].clone()), json!("fld_a"));
    assert_eq!(server.with(|s| s.row("msg_in1").unwrap()["status"].clone()), json!("received"));

    // A plain Archive from the Inbox.
    let mut new = changes.upserts.iter().find(|m| m.provider_id == Some(ProviderId::from("msg_new"))).cloned().unwrap();
    new.label_ids.clear();
    block_on(p.apply(&account, &op(OperationKind::Archive { message_ids: vec![new.id.clone()] }), std::slice::from_ref(&new), &labels)).unwrap();
    assert_eq!(server.with(|s| s.row("msg_new").unwrap()["status"].clone()), json!("archived"));

    // Out of a folder goes back to the Inbox; Trash and Untrash.
    in1.label_ids.clear();
    block_on(p.apply(&account, &op(OperationKind::RemoveLabel { message_ids: vec![in1.id.clone()], label_id: clients.id.clone() }), std::slice::from_ref(&in1), &labels)).unwrap();
    assert_eq!(server.with(|s| (s.row("msg_in1").unwrap()["folderId"].clone(), s.row("msg_in1").unwrap()["status"].clone())), (json!(null), json!("received")));
    block_on(p.apply(&account, &op(OperationKind::Trash { message_ids: vec![in1.id.clone()] }), std::slice::from_ref(&in1), &labels)).unwrap();
    assert_eq!(server.with(|s| s.row("msg_in1").unwrap()["status"].clone()), json!("trash"));
    block_on(p.apply(&account, &op(OperationKind::Untrash { message_ids: vec![in1.id.clone()] }), std::slice::from_ref(&in1), &labels)).unwrap();
    assert_eq!(server.with(|s| s.row("msg_in1").unwrap()["status"].clone()), json!("received"));
    // Moving into Sent is refused rather than guessed at.
    let sent = label(&labels, LabelKind::Sent);
    assert!(matches!(block_on(p.apply(&account, &op(OperationKind::AddLabel { message_ids: vec![in1.id.clone()], label_id: sent.id.clone() }), std::slice::from_ref(&in1), &labels)), Err(ProviderError::Rejected(_))));
    let _ = inbox;

    // Empty Trash removes what the client never downloaded too; a gone message is fine.
    server.with(|s| {
        s.add("msg_old_trash", "trash", "inbound", 0, "Old");
    });
    block_on(p.apply(&account, &op(OperationKind::DeleteForever { message_ids: vec![], provider_ids: vec![ProviderId::from("msg_already_gone")], folder: Some(LabelKind::Trash) }), &[], &labels)).unwrap();
    assert!(server.with(|s| s.row("msg_old_trash").is_none()));
    let after = block_on(p.fetch_changes(&account, &checkpoint)).unwrap();
    assert!(after.deleted.contains(&local_message_id(&account.id, "msg_old_trash")));
    assert!(after.to_download.is_empty(), "older mail is not new: {:?}", after.to_download);
}

#[test]
fn sending_and_reconciling() {
    let server = seeded();
    let p = provider(&server, API_KEY);
    let account = account();
    let labels = block_on(p.fetch_snapshot(&account)).unwrap().labels;
    let original = block_on(p.fetch_messages(&account, &[ProviderId::from("msg_in1")], &labels)).unwrap().remove(0);
    let mut draft = Draft::new(account.id.clone(), DraftKind::Reply, overlook_core::time::now());
    draft.to = vec![Address::named("Ada", "ada@corp.io")];
    draft.bcc = vec![Address::new(None, "boss@example.com".to_owned())];
    draft.subject = "Re: First".into();
    draft.body_text = "Thanks!".into();
    draft.body_html = Some("<p>Thanks!</p>".into());
    draft.in_reply_to = Some(original.id.clone());
    let context = SendContext { sent_label: Some(local_label_id(&account.id, "sent")), in_reply_to: Some(Message { conversation_id: ConversationId::from("conv-1"), ..original.clone() }), labels: labels.clone(), outgoing_font: None };
    let receipt = block_on(p.send(&account, &draft, context)).unwrap();
    let body = server.with(|s| s.sent[0].clone());
    assert_eq!(body["from"], ADDRESS);
    assert_eq!(body["mailboxId"], MAILBOX);
    assert_eq!(body["to"], "Ada <ada@corp.io>");
    assert_eq!(body["bcc"], "boss@example.com");
    assert_eq!(body["inReplyTo"], "<msg_in1@corp.io>");
    assert!(body["html"].as_str().unwrap().contains("Thanks!"));
    assert_eq!(receipt.message.id, local_message_id(&account.id, &receipt.provider_id.0));
    assert_eq!(receipt.message.conversation_id, ConversationId::from("conv-1"));
    assert_eq!(receipt.message.label_ids.iter().collect::<Vec<_>>(), vec![&local_label_id(&account.id, "sent")]);
    assert!(receipt.rfc_message_id.as_deref().is_some_and(|r| r.starts_with("<cf-")));
    assert_eq!(block_on(p.reconcile_send(&account, &draft)).unwrap(), SendOutcome::Delivered(receipt.provider_id.clone()));
    let mut other = draft.clone();
    other.subject = "Something else".into();
    assert_eq!(block_on(p.reconcile_send(&account, &other)).unwrap(), SendOutcome::Unknown);
    // Server limits come back as a clear refusal before anything is sent.
    let mut crowded = draft.clone();
    crowded.cc = (0..60).map(|i| Address::new(None, format!("p{i}@corp.io"))).collect();
    assert!(matches!(block_on(p.send(&account, &crowded, SendContext::default())), Err(ProviderError::Rejected(m)) if m.contains("50")));
}

#[test]
fn messages_go_out_from_the_chosen_send_as_address() {
    let server = seeded();
    let client = Arc::new(MailflareClient::new(&server.base_url(), API_KEY).unwrap());
    let p = MailflareProvider::new(client, MailflareSettings { send_as: vec![ADDRESS.into(), ALIAS.into()], ..settings(&server) });
    let account = account();
    let mut draft = Draft::new(account.id.clone(), DraftKind::New, overlook_core::time::now());
    draft.to = vec![Address::named("Ada", "ada@corp.io")];
    draft.subject = "From the other domain".into();
    draft.body_text = "Hello".into();
    draft.from_address = Some(ALIAS.to_uppercase());

    let raw = crate::outgoing::build_draft_raw(&account, &draft, None, "<a1@drafts>").unwrap();
    assert!(String::from_utf8_lossy(&raw).contains(&format!("From: \"Me Myself\" <{}>", ALIAS.to_uppercase())));
    block_on(p.put_draft(&account, None, &raw, "<a1@drafts>", None)).unwrap().unwrap();
    let saved = server.with(|s| s.rows.values().find(|r| r["subject"] == "From the other domain").cloned().unwrap());
    assert_eq!(saved["fromAddr"], ALIAS);

    block_on(p.send(&account, &draft, SendContext::default())).unwrap();
    assert_eq!(server.with(|s| s.sent[0]["from"].clone()), ALIAS);

    // An address the mailbox can no longer send as is refused before anything is sent.
    draft.from_address = Some("me@gone.example".into());
    assert!(matches!(block_on(p.send(&account, &draft, SendContext::default())), Err(ProviderError::Rejected(m)) if m.contains("me@gone.example")));
    assert_eq!(server.with(|s| s.sent.len()), 1);
}

#[test]
fn drafts_round_trip_with_revisions() {
    let server = seeded();
    let p = provider(&server, API_KEY);
    let account = account();
    let listed = block_on(p.list_drafts(&account)).unwrap();
    assert_eq!(listed.iter().map(|d| d.id.0.as_str()).collect::<Vec<_>>(), vec!["msg_draft"]);

    let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
    draft.to = vec![Address::named("Ada", "ada@corp.io")];
    draft.subject = "Plans".into();
    draft.body_text = "First version".into();
    let raw = crate::outgoing::build_draft_raw(&account, &draft, None, "<d1@drafts>").unwrap();
    let created = block_on(p.put_draft(&account, None, &raw, "<d1@drafts>", None)).unwrap().unwrap();
    assert!(block_on(p.list_drafts(&account)).unwrap().contains(&created));
    let fetched = block_on(p.fetch_draft(&account, &created)).unwrap().unwrap();
    let imported = crate::drafts::import(&account, &created, &fetched).unwrap();
    assert_eq!(imported.draft.subject, "Plans");
    assert_eq!(imported.draft.to, draft.to);

    draft.body_text = "Second version".into();
    let raw = crate::outgoing::build_draft_raw(&account, &draft, None, "<d2@drafts>").unwrap();
    let updated = block_on(p.put_draft(&account, Some(&created), &raw, "<d2@drafts>", None)).unwrap().unwrap();
    assert_eq!(updated.id, created.id);
    assert_ne!(updated.revision, created.revision);
    // The old version no longer matches: neither fetched nor overwritten.
    assert_eq!(block_on(p.fetch_draft(&account, &created)).unwrap(), None);
    assert_eq!(block_on(p.put_draft(&account, Some(&created), &raw, "<d3@drafts>", None)).unwrap(), None);
    assert!(matches!(block_on(p.delete_remote_draft(&account, &created)), Err(ProviderError::Temporary(_))));
    block_on(p.delete_remote_draft(&account, &updated)).unwrap();
    assert!(!block_on(p.list_drafts(&account)).unwrap().iter().any(|d| d.id == created.id));
    block_on(p.delete_remote_draft(&account, &updated)).unwrap();
}

#[test]
fn folders_are_managed_online() {
    let server = seeded();
    let p = provider(&server, API_KEY);
    let account = account();
    let labels = block_on(p.fetch_snapshot(&account)).unwrap().labels;
    let clients = labels.iter().find(|l| l.name == "Clients").cloned().unwrap();
    let projects = block_on(p.create_folder(&account, "Projects", Some(&clients), &labels)).unwrap();
    assert_eq!(projects.name, "Clients/Projects");
    assert!(matches!(block_on(p.create_folder(&account, "Projects", None, &labels)), Err(ProviderError::Rejected(m)) if m.contains("already")));
    assert!(matches!(block_on(p.create_folder(&account, "A/B", None, &labels)), Err(ProviderError::Rejected(_))));
    let labels = block_on(p.fetch_changes(&account, &block_on(p.fetch_snapshot(&account)).unwrap().checkpoint.unwrap())).unwrap().labels.unwrap();
    assert!(labels.iter().any(|l| l.name == "Clients/Projects" && l.id == projects.id));

    let renamed = block_on(p.rename_folder(&account, &clients, "Customers", &labels)).unwrap();
    let names: Vec<(&str, &str)> = renamed.iter().map(|r| (r.old.name.as_str(), r.new.name.as_str())).collect();
    assert_eq!(names, vec![("Clients", "Customers"), ("Clients/Projects", "Customers/Projects")]);
    let labels = block_on(p.fetch_snapshot(&account)).unwrap().labels;
    let projects = labels.iter().find(|l| l.name == "Customers/Projects").cloned().unwrap();
    let moved = block_on(p.move_folder(&account, &projects, None, &labels)).unwrap();
    assert_eq!(moved[0].new.name, "Projects");
    assert!(block_on(p.move_folder(&account, &projects, Some(&label(&labels, LabelKind::Inbox)), &labels)).is_err());
    block_on(p.delete_folder(&account, &projects)).unwrap();
    block_on(p.delete_folder(&account, &projects)).unwrap();
    assert!(block_on(p.delete_folder(&account, &label(&labels, LabelKind::Inbox))).is_err());
}

#[test]
fn attachments_and_raw_bytes_download() {
    let server = seeded();
    let p = provider(&server, API_KEY);
    let account = account();
    let mut draft = Draft::new(account.id.clone(), DraftKind::New, 0);
    draft.to = vec![Address::named("Ada", "ada@corp.io")];
    draft.subject = "With file".into();
    draft.body_text = "See attached".into();
    let dir = std::env::temp_dir().join(format!("overlook-mailflare-att-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("notes.txt"), b"synthetic notes").unwrap();
    draft.attachments.push(DraftAttachment { id: AttachmentId::from("a1"), filename: "notes.txt".into(), mime_type: "text/plain".into(), size_bytes: 15, local_path: dir.join("notes.txt").to_string_lossy().into_owned(), content_id: None });
    let receipt = block_on(p.send(&account, &draft, SendContext::default())).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let attachment = receipt.message.attachments.first().cloned().expect("the Sent copy lists the attachment");
    assert_eq!(attachment.filename, "notes.txt");
    assert_eq!(block_on(p.fetch_attachment(&account, &receipt.message, &attachment)).unwrap(), b"synthetic notes");
    let raw = block_on(p.fetch_original(&account, &receipt.message)).unwrap();
    assert!(String::from_utf8_lossy(&raw).contains("Subject: With file"));
}

#[test]
fn realtime_events_ask_for_a_sync() {
    let server = seeded();
    let client = Arc::new(MailflareClient::new(&server.base_url(), API_KEY).unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut watcher = RealtimeWatcher::start(client, MAILBOX.into(), move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let wait = |n: usize| {
        let until = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) < n && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        calls.load(Ordering::SeqCst)
    };
    assert!(wait(1) >= 1, "a connect asks for a sync");
    let before = calls.load(Ordering::SeqCst);
    server.with(|s| s.add("msg_live", "received", "inbound", 20, "Live"));
    assert!(wait(before + 1) > before, "an event asks for a sync");
    assert!(watcher.is_running());
    watcher.stop();
    assert!(!watcher.is_running());
}

/// Read-only run against a real Mailflare server, for the interoperability matrix:
/// `OVERLOOK_MAILFLARE_TEST_URL=https://mail.example.com OVERLOOK_MAILFLARE_TEST_KEY=ep_… \
///  cargo test -p overlook-provider real_mailflare -- --ignored --nocapture`.
/// Lists mailboxes, takes a snapshot of the first, downloads a few bodies and an attachment,
/// asks for changes, and holds the realtime socket open for a few seconds. Changes nothing.
#[test]
#[ignore]
fn real_mailflare_server_round_trip() {
    let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
    let (Some(url), Some(key)) = (var("OVERLOOK_MAILFLARE_TEST_URL"), var("OVERLOOK_MAILFLARE_TEST_KEY")) else {
        panic!("set OVERLOOK_MAILFLARE_TEST_URL and OVERLOOK_MAILFLARE_TEST_KEY");
    };
    let client = Arc::new(MailflareClient::new(&url, &key).unwrap());
    let info = client.me().unwrap();
    assert!(info.missing_capabilities().is_empty(), "missing capabilities: {:?}", info.missing_capabilities());
    let mailboxes = client.mailboxes().unwrap();
    eprintln!("{} mailboxes", mailboxes.len());
    let mailbox = mailboxes.first().expect("the key reaches no mailbox");
    let account = Account { id: AccountId(format!("mailflare:{}", mailbox.address)), provider: ProviderKind::Mailflare, display_name: mailbox.address.clone(), email: mailbox.address.clone(), created_at: 0 };
    let p = MailflareProvider::new(client.clone(), MailflareSettings { base_url: url.clone(), mailbox_id: mailbox.id.clone(), send_as: mailbox.send_as.clone() });
    block_on(p.probe()).unwrap();
    let snap = block_on(p.fetch_snapshot(&account)).unwrap();
    eprintln!("snapshot: {} labels, {} header rows, {} bodies queued", snap.labels.len(), snap.messages.len(), snap.message_ids.len());
    let batch: Vec<ProviderId> = snap.message_ids.iter().take(10).cloned().collect();
    let messages = block_on(p.fetch_messages(&account, &batch, &snap.labels)).unwrap();
    assert_eq!(messages.len(), batch.len());
    let threaded = messages.iter().filter(|m| m.rfc_message_id.is_some()).count();
    let bodies = messages.iter().filter(|m| m.body.is_cached()).count();
    eprintln!("bodies: {bodies}/{} with a body, {threaded} with a Message-ID", messages.len());
    if let Some((m, a)) = messages.iter().find_map(|m| m.attachments.first().map(|a| (m, a))) {
        let bytes = block_on(p.fetch_attachment(&account, m, a)).unwrap();
        eprintln!("attachment: {} bytes fetched, {} declared", bytes.len(), a.size_bytes);
        assert!(!bytes.is_empty());
    }
    if let Some(m) = messages.first() {
        let raw = block_on(p.fetch_raw(&account, m)).unwrap();
        eprintln!("raw: {} bytes", raw.len());
        assert!(!raw.is_empty());
    }
    let changes = block_on(p.fetch_changes(&account, snap.checkpoint.as_deref().unwrap())).unwrap();
    eprintln!("changes: {} upserts, {} deleted, {} to download", changes.upserts.len(), changes.deleted.len(), changes.message_ids.len());
    let events = Arc::new(AtomicUsize::new(0));
    let counter = events.clone();
    let mut watcher = realtime::RealtimeWatcher::start(client, mailbox.id.clone(), move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && events.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!("realtime: running={} events={}", watcher.is_running(), events.load(Ordering::SeqCst));
    watcher.stop();
}
