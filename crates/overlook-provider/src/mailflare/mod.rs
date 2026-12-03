//! A self-hosted Mailflare server (Cloudflare Worker mail) through its REST API.
//!
//! - `api`: the authenticated blocking client, server feature checks, error mapping.
//! - `mapping`: message rows and folders to Overlook's messages and labels.
//! - `payload`: send and draft payloads taken from Overlook's RFC 822 bytes.
//! - `provider`: the `MailProvider` implementation for one mailbox.
//! - `realtime`: live updates from the realtime WebSocket.

pub mod api;
pub mod mapping;
pub mod payload;
pub mod provider;
pub mod realtime;

#[cfg(any(test, feature = "fake-servers"))]
pub mod fake;
#[cfg(test)]
mod tests;

pub use api::{MailflareClient, RemoteMailbox, ServerInfo};
pub use provider::MailflareProvider;
pub use realtime::RealtimeWatcher;
