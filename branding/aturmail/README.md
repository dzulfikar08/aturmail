<p align="center">
  <img src="branding/aturmail/aturmail-icon-256.png" alt="Aturmail" width="128">
</p>

<h1 align="center">Aturmail</h1>

<p align="center">
  <strong>All your mail, in order.</strong> A native mail and calendar client for Linux and macOS, written in Rust.<br>
  By <a href="https://diatur.com/">Atur</a>. Based on <a href="https://github.com/last-refuge/overlook">Overlook</a> by Last Refuge.
</p>

---

Aturmail keeps every mailbox in one window: Gmail, IMAP accounts such as Zoho Mail, POP3, and
Mailflare. It is local-first, so mail and events live in a database on your machine, changes are
saved here before they are sent, and you can read, search, write and file mail offline.

## Build and run

```bash
make build        # debug build: target/debug/aturmail
make run
make release      # target/release/aturmail
sudo make install # binary, desktop entry, icons under /usr/local
```

Build prerequisites are the same as Overlook's: a recent Rust toolchain (see
`rust-toolchain.toml`), and on Linux the Wayland, X11, fontconfig and D-Bus development headers.
macOS builds with Xcode's command line tools; `scripts/make-macos-archive.sh` makes
`Aturmail.app`.

## Accounts

- **Gmail** uses the Gmail API. This build has no Google client built in: save the OAuth client
  JSON of your own Google Cloud project ("Desktop app" type, Gmail API enabled, publishing status
  *In production* so sign-ins don't expire after a week) as `google-oauth-client.json` in
  `~/.config/aturmail/` (macOS: `~/Library/Application Support/com.Atur.Aturmail/`).
- **Zoho Mail and other IMAP services**: enable IMAP, create an app password, and add the account
  with the address and that password. Zoho organisation accounts use `imappro.zoho.com` (993,
  TLS) and `smtppro.zoho.com` (465, TLS).
- Passwords and tokens are kept in the system keyring (Secret Service on Linux, Keychain on macOS).

## Data

| | Linux | macOS |
|---|---|---|
| Mail database, downloads | `~/.local/share/aturmail` | `~/Library/Application Support/com.Atur.Aturmail` |
| Settings and OAuth clients | `~/.config/aturmail` | `~/Library/Application Support/com.Atur.Aturmail` |

`OVERLOOK_DATA_DIR` and `OVERLOOK_CONFIG_DIR` point a run at another profile.

## Relationship to Overlook

Aturmail is a fork of [Overlook](https://github.com/last-refuge/overlook) (MIT, © Last Refuge).
The Aturmail name and icon replace Overlook's; Overlook's name and logo are Last Refuge's brand.
Branding is applied by one script, `branding/aturmail/rebrand.sh`, so the fork can follow
upstream: rebase onto `upstream/main`, run the script, commit. Fixes that are not about branding
are kept in upstream's naming so they can be offered back.

## Licence

MIT. See [LICENSE](LICENSE); vendored code keeps its own licences (see `vendor/`).
