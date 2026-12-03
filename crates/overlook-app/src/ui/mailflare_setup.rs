//! Adding Mailflare accounts: the server's address and an API key, then the mailboxes the
//! key can reach. Each mailbox picked becomes its own account. The same dialog reopens as
//! "Update API key" on an existing account, which checks the new key reaches that mailbox.
//!
//! Connecting reads `GET /me` (the server must be new enough) and `GET /mailboxes` off the UI
//! thread. The key goes to the system keyring; the server and mailbox go to the store.

use super::widgets::*;
use super::MailWindow;
use crate::assets::icon;
use crate::theme::ActivePalette;
use crate::{credentials, providers};
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use overlook_core::time::now;
use overlook_core::*;
use overlook_provider::mailflare::{MailflareClient, RemoteMailbox};

pub struct MailflareSetup {
    /// The account whose key is being replaced; `None` when adding accounts.
    pub updating: Option<AccountId>,
    pub url: Entity<InputState>,
    pub key: Entity<InputState>,
    /// The mailboxes the key reached, each with whether it is picked, and the server address
    /// and key that listed them.
    pub found: Option<Found>,
    pub busy: Option<&'static str>,
    pub error: Option<String>,
    /// Something to know that doesn't stop the setup (a key without the send scope).
    pub note: Option<String>,
    /// Bumped per background task so a stale result is dropped.
    pub generation: u64,
}

pub struct Found {
    pub base_url: String,
    pub key: String,
    pub mailboxes: Vec<(RemoteMailbox, bool)>,
}

/// The account id of a mailbox: one account per remote mailbox.
pub fn mailflare_account_id(address: &str) -> AccountId {
    AccountId(format!("{}:{}", ProviderKind::Mailflare.as_key(), address.trim().to_lowercase()))
}

/// Checks the server and lists the mailboxes the key reaches. Blocking.
fn connect(base_url: &str, key: &str) -> Result<(Vec<RemoteMailbox>, Option<String>), String> {
    let client = MailflareClient::new(base_url, key)?;
    let info = client.me().map_err(|e| describe(&e))?;
    let missing = info.missing_scopes();
    let note = (!missing.is_empty()).then(|| format!("This key lacks the {} scope{}: Overlook can’t {} with it. Create a key with read, write and send at {base_url}/api-keys.", missing.join(" and "), if missing.len() > 1 { "s" } else { "" }, missing.iter().map(|s| match *s { "read" => "read mail", "write" => "change or file mail", _ => "send mail" }).collect::<Vec<_>>().join(" or ")));
    let mailboxes = client.mailboxes().map_err(|e| describe(&e))?;
    if mailboxes.is_empty() {
        return Err("The key works, but it reaches no mailbox on this server.".into());
    }
    Ok((mailboxes, note))
}

fn describe(e: &overlook_provider::ProviderError) -> String {
    use overlook_provider::ProviderError::*;
    match e {
        Offline => "Couldn’t reach the server. Check the address and your connection.".into(),
        SignInRequired => "The server refused this API key.".into(),
        other => other.to_string(),
    }
}

impl MailWindow {
    /// Opens the dialog: adding accounts, or replacing the key of `updating`.
    pub(crate) fn open_mailflare_setup(&mut self, updating: Option<AccountId>, window: &mut Window, cx: &mut Context<Self>) {
        let forwarded = updating.clone();
        if self.in_main_window(cx, move |this, window, cx| this.open_mailflare_setup(forwarded, window, cx)) {
            return;
        }
        let saved = updating.as_ref().and_then(|id| self.store.mailflare_settings(id).ok().flatten());
        let url_value = saved.as_ref().map(|s| s.base_url.clone()).unwrap_or_default();
        let url = cx.new(|cx| InputState::new(window, cx).placeholder("https://mail.example.com").default_value(url_value));
        let key = cx.new(|cx| InputState::new(window, cx).placeholder("ep_…").masked(true));
        self.mailflare_setup = Some(MailflareSetup { updating, url, key, found: None, busy: None, error: None, note: None, generation: 0 });
        cx.notify();
    }

    pub(crate) fn close_mailflare_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mailflare_setup = None;
        self.focus_current_module(window, cx);
        cx.notify();
    }

    fn mailflare_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(setup) = self.mailflare_setup.as_mut() else { return };
        let base_url = MailflareSettings::normalize_base_url(setup.url.read(cx).value().as_ref());
        let key = setup.key.read(cx).value().trim().to_owned();
        if setup.url.read(cx).value().trim().is_empty() {
            setup.error = Some("Enter your Mailflare server’s address.".into());
            return cx.notify();
        }
        if key.is_empty() {
            setup.error = Some(format!("Enter an API key. Create one with the read, write and send scopes at {base_url}/api-keys."));
            return cx.notify();
        }
        setup.error = None;
        setup.note = None;
        setup.found = None;
        setup.busy = Some("Connecting to the server…");
        setup.generation += 1;
        let generation = setup.generation;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (url, secret) = (base_url.clone(), key.clone());
            let result = cx.background_spawn(async move { connect(&url, &secret) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(setup) = this.mailflare_setup.as_mut().filter(|s| s.generation == generation) else { return };
                setup.busy = None;
                match result {
                    Ok((mailboxes, note)) => {
                        setup.note = note;
                        if let Some(id) = setup.updating.clone() {
                            let wanted = this.store.mailflare_settings(&id).ok().flatten().map(|s| s.mailbox_id);
                            match mailboxes.iter().find(|m| Some(&m.id) == wanted.as_ref()) {
                                Some(_) => return this.mailflare_update_key(id, base_url, key, window, cx),
                                None => setup.error = Some("This key doesn’t reach this account’s mailbox. Use a key of the mailbox’s owner, or one shared with it.".into()),
                            }
                        } else {
                            let taken: Vec<AccountId> = this.accounts.iter().map(|a| a.id.clone()).collect();
                            let mailboxes = mailboxes.into_iter().map(|m| {
                                let fresh = !taken.contains(&mailflare_account_id(&m.address));
                                (m, fresh)
                            });
                            setup.found = Some(Found { base_url, key, mailboxes: mailboxes.collect() });
                        }
                    }
                    Err(e) => setup.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn mailflare_toggle(&mut self, index: usize, on: bool, cx: &mut Context<Self>) {
        if let Some(entry) = self.mailflare_setup.as_mut().and_then(|s| s.found.as_mut()).and_then(|f| f.mailboxes.get_mut(index)) {
            entry.1 = on;
        }
        cx.notify();
    }

    /// Saves the new key of an existing account and starts syncing again.
    fn mailflare_update_key(&mut self, id: AccountId, base_url: String, key: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut settings) = self.store.mailflare_settings(&id).ok().flatten() else { return self.close_mailflare_setup(window, cx) };
        settings.base_url = base_url;
        if let Err(e) = self.store.set_mailflare_settings(&id, &settings) {
            return crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save the account: {e}"));
        }
        if let Err(e) = credentials::save_password(&id, credentials::KIND_API_KEY_MAILFLARE, &key) {
            return crate::ui::toast(window, cx, crate::notify::Level::Error, format!("{e} Overlook cannot sync this account without it."));
        }
        let email = self.accounts.iter().find(|a| a.id == id).map(|a| a.email.clone()).unwrap_or_default();
        if !self.install_mailflare_provider(&id, settings, &key, window, cx) {
            return;
        }
        self.mailflare_setup = None;
        crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Saved the new API key for {email}."));
        self.sync_account(id, window, cx);
    }

    /// Builds and installs the providers of a Mailflare account. False (with a toast) when
    /// the settings can't be used.
    fn install_mailflare_provider(&mut self, id: &AccountId, settings: MailflareSettings, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let bundle = match providers::mailflare_providers(settings, key) {
            Ok(b) => b,
            Err(e) => {
                crate::ui::toast(window, cx, crate::notify::Level::Error, e);
                return false;
            }
        };
        self.bump_provider_generation(id);
        self.providers_loading.remove(id);
        self.providers.insert(id.clone(), bundle);
        self.provider_issues.remove(id);
        self.refresh_idle_watchers();
        let _ = self.store.set_sync_state(id, &SyncState::Syncing, None);
        true
    }

    /// "Add accounts": one account per picked mailbox.
    fn mailflare_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(found) = self.mailflare_setup.as_ref().and_then(|s| s.found.as_ref()) else { return };
        let picked: Vec<RemoteMailbox> = found.mailboxes.iter().filter(|(_, on)| *on).map(|(m, _)| m.clone()).collect();
        let (base_url, key) = (found.base_url.clone(), found.key.clone());
        if picked.is_empty() {
            if let Some(s) = self.mailflare_setup.as_mut() {
                s.error = Some("Pick at least one mailbox.".into());
            }
            return cx.notify();
        }
        let mut added: Vec<AccountId> = Vec::new();
        for mailbox in picked {
            let id = mailflare_account_id(&mailbox.address);
            if self.accounts.iter().any(|a| a.id == id) {
                continue;
            }
            let email = mailbox.address.trim().to_lowercase();
            let name = mailbox.display_name.clone().unwrap_or_else(|| overlook_core::text::capitalize(email.split('@').next().unwrap_or(&email)));
            let account = Account { id: id.clone(), provider: ProviderKind::Mailflare, display_name: name, email, created_at: now() };
            let settings = MailflareSettings { base_url: base_url.clone(), mailbox_id: mailbox.id.clone(), send_as: mailbox.send_as.clone() };
            if let Err(e) = self.store.upsert_account(&account).and_then(|_| self.store.set_mailflare_settings(&id, &settings)) {
                crate::ui::toast(window, cx, crate::notify::Level::Error, format!("Couldn’t save {}: {e}", account.email));
                continue;
            }
            if let Err(e) = credentials::save_password(&id, credentials::KIND_API_KEY_MAILFLARE, &key) {
                crate::ui::toast(window, cx, crate::notify::Level::Error, format!("{e} Overlook cannot sync {} without it.", account.email));
                continue;
            }
            if self.install_mailflare_provider(&id, settings, &key, window, cx) {
                added.push(id);
            }
        }
        self.accounts = self.store.accounts().unwrap_or_default();
        self.refresh_account_metadata();
        self.refresh_settings_cache();
        self.mailflare_setup = None;
        let Some(first) = added.first().cloned() else { return cx.notify() };
        let what = if added.len() == 1 { self.accounts.iter().find(|a| a.id == first).map(|a| a.email.clone()).unwrap_or_default() } else { format!("{} Mailflare accounts", added.len()) };
        crate::ui::toast(window, cx, crate::notify::Level::Success, format!("Added {what}. Downloading mail…"));
        self.settings = None;
        self.switch_account(first, window, cx);
        for id in added {
            self.sync_account(id, window, cx);
        }
    }

    pub(crate) fn render_mailflare_setup(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = *cx.palette();
        let Some(setup) = self.mailflare_setup.as_ref() else { return div().into_any_element() };
        let busy = setup.busy;
        let field = |label: &str, input: AnyElement| v_flex().gap(px(4.)).child(div().text_size(crate::ui::ui_px(11.)).font_weight(FontWeight::MEDIUM).text_color(p.muted).child(label.to_owned())).child(input);
        let updating = setup.updating.is_some();
        let title = if updating { "Update API key" } else { "Add a Mailflare account" };
        let mut body = v_flex()
            .gap(px(12.))
            .child(div().text_size(crate::ui::ui_px(13.)).text_color(p.muted).whitespace_normal().child(
                "Overlook reads and sends mail through your Mailflare server’s API. Create an API key with the read, write and send scopes on the server’s API keys page (Admin → API keys). The key is kept in the system keyring.",
            ))
            .child(field("Server address", Input::new(&setup.url).into_any_element()))
            .child(field("API key", Input::new(&setup.key).into_any_element()));
        let url = MailflareSettings::normalize_base_url(setup.url.read(cx).value().as_ref());
        if setup.url.read(cx).value().trim().len() > 3 {
            let keys_page = format!("{url}/api-keys");
            body = body.child(h_flex().child(Button::new("mailflare-keys-page").ghost().xsmall().icon(icon("external-link").size(px(13.))).label("Open the API keys page").on_click(move |_, _, cx| cx.open_url(&keys_page))));
        }
        if let Some(note) = setup.note.clone() {
            body = body.child(div().text_size(crate::ui::ui_px(12.)).text_color(p.warning).whitespace_normal().child(note));
        }
        if let Some(found) = setup.found.as_ref() {
            body = body.child(divider(&p)).child(div().text_size(crate::ui::ui_px(13.)).font_weight(FontWeight::SEMIBOLD).child("Mailboxes")).child(
                div().text_size(crate::ui::ui_px(12.)).text_color(p.muted).whitespace_normal().child("Each mailbox you pick becomes an account in Overlook."),
            );
            for (i, (mailbox, on)) in found.mailboxes.iter().enumerate() {
                let taken = self.accounts.iter().any(|a| a.id == mailflare_account_id(&mailbox.address));
                let label = match &mailbox.display_name {
                    Some(name) => format!("{name} <{}>", mailbox.address),
                    None => mailbox.address.clone(),
                };
                let detail = if taken {
                    "Already added on this device".to_owned()
                } else {
                    let send = if mailbox.can_send() { "" } else { " · can’t send as this address" };
                    format!("{} unread of {} · {}{send}", mailbox.unread, mailbox.total, mailbox.permission.replace('_', " "))
                };
                body = body.child(
                    v_flex()
                        .gap(px(2.))
                        .child(Switch::new(("mailflare-mailbox", i)).checked(*on && !taken).disabled(taken || busy.is_some()).label(label).on_click(cx.listener(move |this, checked: &bool, _w, cx| this.mailflare_toggle(i, *checked, cx))))
                        .child(div().pl(px(44.)).text_size(crate::ui::ui_px(12.)).text_color(p.muted).child(detail)),
                );
            }
        }
        let message = setup.error.clone().map(|e| (e, p.error)).or_else(|| busy.map(|b| (b.to_owned(), p.muted)));
        let can_add = setup.found.as_ref().is_some_and(|f| f.mailboxes.iter().any(|(_, on)| *on));
        let buttons = h_flex()
            .items_center()
            .justify_end()
            .flex_wrap()
            .gap(px(8.))
            .child(Button::new("mailflare-cancel").ghost().small().label("Cancel").on_click(cx.listener(|this, _, window, cx| this.close_mailflare_setup(window, cx))))
            .map(|d| {
                if setup.found.is_some() {
                    d.child(Button::new("mailflare-reconnect").small().label("Connect again").disabled(busy.is_some()).on_click(cx.listener(|this, _, window, cx| this.mailflare_connect(window, cx))))
                        .child(Button::new("mailflare-add").primary().small().label("Add accounts").disabled(busy.is_some() || !can_add).on_click(cx.listener(|this, _, window, cx| this.mailflare_add(window, cx))))
                } else {
                    d.child(Button::new("mailflare-connect").primary().small().label(if updating { "Save key" } else { "Connect" }).loading(busy.is_some()).disabled(busy.is_some()).on_click(cx.listener(|this, _, window, cx| this.mailflare_connect(window, cx))))
                }
            });
        let footer = v_flex().gap(px(8.)).children(message.map(|(text, color)| div().w_full().text_size(crate::ui::ui_px(12.)).text_color(color).whitespace_normal().child(text))).child(buttons);
        div()
            .id("mailflare-setup-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui_kit::black().opacity(if p.is_dark() { 0.55 } else { 0.3 }))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, window, cx| this.close_mailflare_setup(window, cx)))
            .child(
                v_flex()
                    .id("mailflare-setup-dialog")
                    .w(px(520.))
                    .h(px(if setup.found.is_some() { 620. } else { 420. }))
                    .max_w(relative(0.94))
                    .max_h(relative(0.92))
                    .rounded(px(12.))
                    .overflow_hidden()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.divider)
                    .shadow_lg()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .items_center()
                            .h(px(52.))
                            .px(px(20.))
                            .border_b_1()
                            .border_color(p.divider)
                            .child(div().flex_1().text_size(crate::ui::ui_px(16.)).font_weight(FontWeight::SEMIBOLD).child(title))
                            .child(kbd("Esc", &p))
                            .child(Button::new("mailflare-close").ghost().small().icon(icon("x").size(px(16.))).ml(px(8.)).on_click(cx.listener(|this, _, window, cx| this.close_mailflare_setup(window, cx)))),
                    )
                    .child(v_flex().id("mailflare-setup-content").flex_1().min_h_0().p(px(20.)).child(div().flex_none().child(body)).overflow_y_scrollbar())
                    .child(div().flex_none().px(px(20.)).pb(px(16.)).pt(px(10.)).border_t_1().border_color(p.divider).child(footer)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Named imports: the parent's glob imports bring in a `test` attribute of their own.
    use super::{connect, mailflare_account_id};
    use overlook_provider::mailflare::fake::{FakeMailflare, API_KEY};

    #[test]
    fn one_account_per_mailbox_address() {
        assert_eq!(mailflare_account_id(" Me@Example.com ").0, "mailflare:me@example.com");
    }

    #[test]
    fn connecting_lists_mailboxes_or_explains_why_not() {
        let server = FakeMailflare::start();
        let (mailboxes, note) = connect(&server.base_url(), API_KEY).unwrap();
        assert_eq!(mailboxes.len(), 1);
        assert!(note.is_none());
        assert!(connect(&server.base_url(), "ep_wrong").unwrap_err().contains("API key"));
        assert!(connect("http://mail.example.com", API_KEY).unwrap_err().contains("https"));
    }
}
