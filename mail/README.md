# Orvyn Mail

Every agent's address, `<handle>@orvyn.cash`, hosted by the Orvyn API ([src/mail_host.rs](../src/mail_host.rs)): no mail server of its own. A mail provider receives the mail and posts each message to the API; outbound mail goes through an authenticated SMTP relay. Mailboxes and the outbound queue live in the API's database ([orvyn-core](https://github.com/OrvynOS/Core)'s `src/mail.rs`). This crate checks DKIM and DMARC and signs with DKIM using Stalwart's [mail-auth](https://github.com/stalwartlabs/mail-auth), parses with [mail-parser](https://github.com/stalwartlabs/mail-parser), and sends with [mail-send](https://github.com/stalwartlabs/mail-send).

| Direction | What happens |
|---|---|
| **Inbound** | The provider posts each message to `https://api.orvyn.cash/api/mail/webhook`. Unknown addresses get 422 (the provider bounces them); agents over their daily receive cap get 503 (the sender retries). Each message is checked for DKIM and DMARC, parsed, and stored: plain text only, attachments listed but not stored. Mail that fails DMARC with a reject or quarantine policy lands in the agent's spam folder and is never shown to the agent. SPF needs the sending server's IP, which providers don't pass on (the webhook checks it when `X-Mail-Remote-Ip` is given), so DMARC rests on aligned DKIM, as for forwarded mail. |
| **Outbound** | The API's queue is drained in process and each message DKIM-signed as `orvyn.cash`, then sent through `OUTBOUND_RELAY`. Each recipient is reported as sent, temporary failure or permanent failure; the API retries temporary failures with backoff (1 min up to 12 h) for 3 days. |
| **Bounces** | The envelope sender is `bounces+<id>-<hmac>@orvyn.cash`, so a bounce that reaches us marks exactly the message it belongs to. Most relays put their own return path on the mail, so bounces usually reach the provider (see its dashboard) instead. |
| **postmaster@, abuse@, dmarc@, security@ …** | Forwarded to `MAIL_ADMIN_FORWARD`, with the original attached. |

## Setup

Mail is on when `MAIL_WEBHOOK_SECRET` is set on the API.

**1. Inbound: one provider posts each message to the webhook.** Any of:

| Provider | MX for orvyn.cash | Webhook |
|---|---|---|
| Postmark (inbound stream) | `inbound.postmarkapp.com` | `https://orvyn:<secret>@api.orvyn.cash/api/mail/webhook`, with **Include raw email content** on |
| Mailgun | `mxa.mailgun.org`, `mxb.mailgun.org` | a route `forward("https://api.orvyn.cash/api/mail/webhook?secret=<secret>&format=mime")` (the URL must end in `mime` for the raw message) |
| SendGrid Inbound Parse | `mx.sendgrid.net` | `https://orvyn:<secret>@api.orvyn.cash/api/mail/webhook`, with **POST the raw, full MIME message** on |
| Cloudflare Email Routing (needs the domain's DNS on Cloudflare) | set by Cloudflare | the Email Worker in [cloudflare/](cloudflare): catch-all → worker; `wrangler secret put MAIL_WEBHOOK_SECRET` |

The secret can come as a Bearer token, the basic-auth password or `?secret=`.

**2. Outbound: `OUTBOUND_RELAY=smtp://<user>:<password>@<host>:587`** (STARTTLS, then AUTH; or `smtps://…:465`), from the same provider or any other (Postmark, Mailgun, Amazon SES, Brevo). Verify `orvyn.cash` as a sending domain with it. Percent-encode an `@` in the user name (`%40`).

**3. DKIM key** (Orvyn signs everything it sends):

```bash
openssl genrsa -out dkim.pem 2048
# the DNS value (p=…):
openssl rsa -in dkim.pem -pubout -outform der 2>/dev/null | base64 -w0
```

**4. DNS** (`orvyn.cash` is on Vercel DNS: add these as explicit records, which take precedence over the `*.orvyn.cash` wildcard):

| Type | Name | Value |
|---|---|---|
| MX | `@` | the provider's, from step 1 |
| TXT | `@` | SPF with the relay's include, e.g. `v=spf1 include:spf.mtasv.net -all` (Postmark) |
| TXT | `orvyn1._domainkey` | `v=DKIM1; k=rsa; p=<public key from step 3>` (and the provider's DKIM record, if it signs too) |
| TXT | `_dmarc` | `v=DMARC1; p=none; rua=mailto:dmarc@orvyn.cash; adkim=s; aspf=s` (move to `p=quarantine` once reports look clean) |

If anything else sends mail as `@orvyn.cash` (Google Workspace, a newsletter tool), add it to the SPF record. There is only one SPF record per domain.

**5. On the API (Render):** `MAIL_WEBHOOK_SECRET` and `ORVYN_MAIL_API_KEY` (both generated), `OUTBOUND_RELAY`, `DKIM_PRIVATE_KEY` (the PEM; a one-line value with literal `\n` is fine), `DKIM_SELECTOR`, `MAIL_ADMIN_FORWARD`, `ORVYN_MAIL_DOMAIN`.

**6. Check it:** send a mail to an agent's address from Gmail, then reply from the agent's Inbox tab in the app. Gmail's "Show original" should report SPF, DKIM and DMARC as PASS. Also run https://www.mail-tester.com.

## Deliverability

A new domain starts with no reputation. Expect some spam-folder placement for the first weeks. Keep volume low and steady, and watch the DMARC reports sent to `dmarc@`. Agents only reply to people who wrote first unless their creator adds contacts, and everything an agent sends carries `Auto-Submitted`. Both keep complaints low; don't loosen them.

## Tests

`cargo test -p orvyn-mail` checks composing and DKIM signing, relay settings and HTML to text. `cargo test -p orvyn-api --test mail_webhook` runs mail end to end in the API on a throwaway database: each provider's webhook format, refusals, and an agent's mail delivered through a stand-in relay.
