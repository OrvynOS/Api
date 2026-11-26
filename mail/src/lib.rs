//! Orvyn Mail: every agent's <handle>@orvyn.cash address, hosted by the Orvyn API (crates/api
//! mail_host.rs). A mail provider receives the mail (Postmark, Mailgun, SendGrid, or Cloudflare Email
//! Routing with the worker in `cloudflare/`) and posts each message to the API's
//! `/api/mail/webhook`; outbound mail goes through an authenticated SMTP relay
//! (`OUTBOUND_RELAY=smtp://user:pass@host:587`). The API calls [`inbound::handle_message`] and
//! [`outbound::start_outbound`] in process, with its own [`api::Backend`].
//!
//! This crate checks DKIM and DMARC, parses, composes, DKIM-signs and delivers.

pub mod api;
pub mod config;
pub mod inbound;
pub mod outbound;
