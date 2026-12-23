# FayMail

**Self-hosted alternative to Mailgun and Resend: receive and send email on your domain, with an API, mail apps and AI (MCP) built in.**

Apps send and receive mail over HTTP with keys that open exactly one mailbox. People use the dashboard or their mail app. Mail arrives on your own server. Outgoing mail is relayed through your own Amazon SES or Resend account, so you keep their deliverability and pay their sending price. [Maddy](https://github.com/foxcpp/maddy) handles SMTP, PostgreSQL keeps the records, and many tenants share one server.

[![CI](https://github.com/Hanzla-Double3/faymail/actions/workflows/ci.yml/badge.svg)](https://github.com/Hanzla-Double3/faymail/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

![FayMail demo: reading a customer message, replying, then the domains, sending and mailbox pages and dark mode](docs/images/demo.gif)

> **Used in production** since December 2026 on a public server, with an Amazon SES relay and S3 storage. Every feature also passes automated tests on each change. Browser push and some mail apps have not been tried live yet: see [what is untested](PHASES.md).

## Quick start

On a Linux server with Docker, ports 25, 80 and 443 open, and a hostname pointing at it:

```sh
git clone https://github.com/Hanzla-Double3/faymail.git && cd faymail && ./deploy init mail.example.org && ./deploy up && ./deploy tenant-create "Example" 10737418240
```

The last step prints the tenant's ID and an admin key for programs. Run `./deploy invite you@example.org --operator --tenant TENANT_ID --print`, open the printed link on `https://mail.example.org` and choose a password. The [deployment guide](docs/deployment.md) covers DNS and connecting SES or Resend.

## How it compares

| | FayMail | Mailgun | Resend | Postal | mailcow |
|---|---|---|---|---|---|
| Runs on | Your server | Their cloud | Their cloud | Your server | Your server |
| Licence | MIT | Proprietary | Proprietary | MIT | GPL-3.0 |
| HTTP API to send | Yes | Yes | Yes | Yes | No (SMTP only) |
| Receiving | Stored mailboxes, read by API or IMAP | Forwarded to your URL by routes | Received and forwarded by webhook | Forwarded to a URL, SMTP server or address | Stored mailboxes, IMAP and POP3 |
| Mail apps (IMAP and SMTP) | Yes, per mailbox | No | No | No | Yes, plus webmail |
| Many customers on one server | Yes, with separate limits and an operator console | Not applicable | Not applicable | Organizations and servers | Domains and admins |
| MCP server for AI assistants | Built in, scoped by key | Official, runs locally | Official, hosted or local | No official one | Community projects only |
| How mail goes out | Through your SES or Resend account | Their IPs | Their IPs | Your server's IPs | Your server's IPs |
| Cost | Free. You pay for a server with 1 GB of memory and your relay, such as SES at $0.10 per 1,000 emails | Free: 3,000 a month, 100 a day. Paid from $15 for 10,000 | Free: 3,000 a month, 100 a day. Paid from $20 for 50,000 | Free. You pay for the server and its IP reputation | Free. Needs at least 6 GiB of memory |

Checked on 21 December 2026 against [Mailgun pricing](https://www.mailgun.com/pricing/), [Resend pricing](https://resend.com/pricing), [Amazon SES pricing](https://aws.amazon.com/ses/pricing/), the [Postal docs](https://docs.postalserver.io/welcome/feature-list) and [repository](https://github.com/postalserver/postal), the [mailcow site](https://mailcow.email/) and [requirements](https://docs.mailcow.email/getstarted/prerequisite-system/), and the [Mailgun](https://documentation.mailgun.com/docs/mailgun/mcp) and [Resend](https://resend.com/docs/mcp-server) MCP docs. Prices change, so check them before you decide. Resend counts received mail toward its quota.

Pick FayMail when you want an API-first mail service on your own domain and server, with real mailboxes, and still want SES or Resend to deliver. Pick a hosted service when you would rather not run a server at all.

## What you get

- **Receive** — Sync new mail with a cursor that never skips a message. Read text and sanitized HTML, or download the original and its attachments.
- **Auto-forward** — New mail in a mailbox also goes to a colleague's mailbox, or to any address that confirms once. Forwards keep attachments as they were, answers go to the original sender, and mail that fails the sender checks stays. See [auto-forward](docs/forwarding.md).
- **Aliases and catch-all** — Give a mailbox more addresses, such as sales@ and help@, without counting them as mailboxes. A domain can send mail for unknown addresses to one mailbox; this is off by default because most of that mail is spam.
- **Send-only addresses** — Addresses such as codes@ or reports@ for sign-in codes, reports and notifications. They send like any mailbox but have no inbox, use no storage, and mail sent to them is refused.
- **Send** — Queue a message with CC, Reply-To and up to 10 MB of attachments, using an idempotency key. FayMail retries safe failures, and never resends a message whose outcome is unknown.
- **Scheduled sends** — Set a time up to 30 days ahead with `send_at` or **Send later** in the dashboard, and cancel until the message goes out.
- **Bulk mail** — Batches of up to 100 messages, with the one-click unsubscribe Gmail and Yahoo require. An unsubscribe stops later bulk mail to that address while receipts and codes still arrive.
- **Delivery status** — Signed Resend and SES events update each recipient. Bounces and complaints block further mail to that address.
- **One-click DNS** — With Domain Connect set up, people add a domain's records at providers that support it with one click. See [Domain Connect](docs/domain-connect.md).
- **Open tracking** — Optional per mailbox and off by default. Shows when a sent HTML message was opened, without storing IP addresses or devices. See [open tracking](docs/open-tracking.md).
- **Notifications** — Signed webhooks or browser push announce new mail without revealing its content.
- **Sign-in** — People sign in to the dashboard with an email and password, with optional two-step sign-in by emailed code and backup codes. Admins add other admins and mailbox users, whose password also opens mail apps. API keys are for programs.
- **Tenant isolation** — PostgreSQL row-level security, keys that open one mailbox for reading, sending or both, storage limits and daily sending limits.
- **Storage** — Raw mail stays on local disk or in a private S3-compatible bucket.
- **Mail apps, if you want them** — Turn on IMAP and SMTP submission next to the API, and connect Outlook, Apple Mail, Thunderbird or a phone to chosen mailboxes with their own mail-app passwords. Mail sent from an app follows the same limits, suppressions and delivery tracking as the API.
- **AI assistants** — A built-in MCP server at `/mcp` lets ChatGPT, Claude or another assistant set up domains, create addresses, and read and answer mail with a scoped key. With a **Replies only** key the server lets it answer only the people who wrote to it. It can still read the whole mailbox and could be tricked into telling a sender what is in it, so give an assistant a mailbox of its own. Answers stay in their thread. The dashboard's **Copy for AI** button gives an assistant your domains and DNS records without any keys.
- **Hosted mode** — Set `FAY_MODE=saas` for public pages with your own plan cards and footer links, ready for search engines if you want that, sign-up with a confirmed email and a password, trials, a free allowance or a pause with an upgrade link when a trial ends, monthly sending limits and an operator console with charts of sends, bounces, the queue and failures.
- **Operations** — One script installs, upgrades, backs up and restores a server.

Mail apps get folders, a mailbox can keep copies of what the API sends in Sent, and mail can be imported from another provider over IMAP or from an uploaded mbox or Google Takeout file. Importing is off until the operator turns it on. There is no spam filter, virus scanner or billing. Outgoing mail cannot have custom headers. BCC is available from mail apps only.

## Dashboard

| Settle uncertain sends and set up a provider | Control notifications and keys per mailbox |
|---|---|
| ![Sending page](docs/images/sending.png) | ![Mailbox page](docs/images/mailbox.png) |

| Inbox | Dark mode |
|---|---|
| ![FayMail inbox with a customer message open](docs/images/inbox.png) | ![Inbox in dark mode](docs/images/dark.png) |

| Phone |
|---|
| <img src="docs/images/phone-inbox.png" alt="Inbox on a phone" width="240"> <img src="docs/images/phone-sent.png" alt="Sent mail on a phone in dark mode" width="240"> |

## Use the API

```sh
curl https://mail.example.org/v1/send \
  -H "Authorization: Bearer $SEND_KEY" -H "Content-Type: application/json" \
  -H "Idempotency-Key: order-2214-receipt" \
  -d '{"to":["mira@example.net"],"subject":"Receipt","text":"Thanks for your order."}'

curl https://mail.example.org/v1/mail/sync \
  -H "Authorization: Bearer $READ_KEY" -H "Content-Type: application/json" \
  -d '{"last_email_id":"0","limit":50}'
```

The From address comes from the key, so a key cannot send as anyone else. See the [OpenAPI file](openapi.yaml), the sync client ([Python](examples/sync.py), [Node.js](examples/sync.mjs)) and the webhook receiver ([Python](examples/webhook.py), [Node.js](examples/webhook.mjs)).

## Install

The [quick start](#quick-start) installs everything with one command. The [deployment guide](docs/deployment.md) covers DNS, sending, your own PostgreSQL, backups and upgrades. To work on the code, follow the [development setup](SETUP.md).

### Memory use

Measured on a laptop with the release image and a local PostgreSQL 17. These are single runs of memory private to the processes, without file cache or the separate sending relay.

| State | Whole stack | FayMail's five processes |
|---|---|---|
| Idle | 97 MiB | 7 MiB |
| After 200 small messages | 145 MiB | 8 MiB |
| After receiving and downloading 24 messages of 10 MB, 8 at a time | 204 MiB | 47 MiB |

Large messages are held in memory while they are processed. The API peaked at 68 MiB and the receiver at 50 MiB in that last test. Use a server with at least 1 GB of memory, and about 2 GB to build the image on it.

## How it works

```text
Internet ── SMTP 25 ──→ Maddy ──→ receive ──→ PostgreSQL + raw mail store
Apps and browsers ── HTTPS ──→ Caddy ──→ api ──↗        │
                                                        ├─→ send-worker ──→ relay Maddy ──→ Resend or SES
                                                        └─→ notify-worker ──→ webhooks and browser push
```

One Rust binary provides every FayMail process. The [architecture](ARCHITECTURE.md) explains the guarantees behind sync, sending and isolation.

## Project

[Contributing](CONTRIBUTING.md) · [Security policy](SECURITY.md) · [Phase history and test evidence](PHASES.md) · [Offline transport lab](docs/transport-lab.md)

FayMail is available under the [MIT License](LICENSE). Maddy, PostgreSQL and Caddy run as separate programs under their own licenses.
