# Mailflare accounts

Aturmail can use a self-hosted Mailflare server (mail on Cloudflare
Workers) through its REST API. Each Mailflare mailbox becomes one account in Aturmail.

## What you need

- A Mailflare server with API version 1.1 or later. Aturmail checks `GET /api/v1/me` and
  refuses older servers with "Update your Mailflare server".
- An API key. On the server, open **Admin → API keys** (`https://<your server>/api-keys`)
  and create a key with the **read**, **write** and **send** scopes. Without `write`, flags,
  moves, folders and drafts fail; without `send`, sending fails.

## Adding the account

1. **Add account → Mailflare** (or start Aturmail with `OVERLOOK_SIGN_IN=mailflare`).
2. Enter the server address, like `https://mail.example.com`, and the API key, then
   **Connect**. The address must be `https://`; plain `http://` works only for a server on
   this computer.
3. Pick the mailboxes to add. Shared mailboxes the key's owner can read are listed too.
   Each picked mailbox becomes its own account, named after the mailbox.

The key is kept in the system keyring (one copy per account). The server address and the
mailbox id are kept in Aturmail's database. If the key is revoked, the account asks for a
new one: **Update API key** reopens the dialog and checks that the new key still reaches
the mailbox.

## How it syncs

- The first sync lists the whole mailbox from the server's change feed (headers only) and
  downloads the newest 500 messages in full; older bodies download when opened.
- After that, Aturmail reads only what changed since its last position in the change feed.
  New mail, flags, moves and permanent deletes made elsewhere all show up.
- Live updates come over the server's realtime WebSocket. Any event for the mailbox makes
  Aturmail read the change feed. A lost connection is retried with backoff.

## Folders

Inbox, Sent, Archive, Spam and Trash map to Mailflare's statuses. Custom folders appear
below them, nested as on the server, and can be created, renamed, moved and deleted from
Aturmail. Folder names must be unique across the whole mailbox (a Mailflare rule). Deleting
a folder puts its messages back in the Inbox. **Empty Trash** and **Empty Spam** delete
permanently on the server.

## Sending and drafts

Messages are written in Aturmail as usual and handed to the server as fields (recipients,
text and HTML bodies, attachments, and the reply headers). Limits from the server: at most
50 recipients and 10 attachments per message. Cloudflare chooses the outgoing Message-ID.

Drafts sync both ways. A draft edited elsewhere while open here is kept as a conflict copy,
as for other accounts.

## Known limits

- Images embedded in the HTML (`cid:`) go out as ordinary attachments, because the send API
  has no Content-ID field; recipients may see them as files rather than inline.
- A read-receipt request can't be sent: the API sets no extra headers.
- An empty subject is sent as a single space (the server requires a subject).
- If the connection drops just as a message is sent, Aturmail looks for a recent sent
  message with the same subject and recipients. If it finds none, the message stays in the
  Outbox as "not sure it was sent" for you to decide, rather than being sent twice.
- No calendar or contacts: Mailflare has none.
