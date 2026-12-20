# FayMail

**A self-hosted mail API for many tenants, with a built-in dashboard.** Apps send and receive mail over HTTP with keys that open exactly one mailbox. [Maddy](https://github.com/foxcpp/maddy) speaks SMTP, PostgreSQL keeps the records, and your own Resend or Amazon SES account delivers outgoing mail.

[![CI](https://github.com/Hanzla-Double3/faymail/actions/workflows/ci.yml/badge.svg)](https://github.com/Hanzla-Double3/faymail/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

![FayMail inbox with a customer message open](docs/images/inbox.png)

> **Status: early.** Everything below passes automated tests on local containers. It has not yet run on a public server, with live Resend or SES accounts, or with real browser push services. See [what is untested](PHASES.md).

## What you get

- **Receive** — Sync new mail with a cursor that never skips a message. Read text and sanitized HTML, or download the original and its attachments.
- **Send-only addresses** — Addresses such as codes@ or reports@ for sign-in codes, reports and notifications. They send like any mailbox but have no inbox, use no storage, and mail sent to them is refused.
- **Send** — Queue a message with CC, Reply-To and up to 10 MB of attachments, using an idempotency key. FayMail retries safe failures, and never resends a message whose outcome is unknown.
- **Delivery status** — Signed Resend and SES events update each recipient. Bounces and complaints block further mail to that address.
- **Notifications** — Signed webhooks or browser push announce new mail without revealing its content.
- **Tenant isolation** — PostgreSQL row-level security, separate read and send keys, storage limits and daily sending limits.
- **Storage** — Raw mail stays on local disk or in a private S3-compatible bucket.
- **Mail apps, if you want them** — Turn on IMAP and SMTP submission next to the API, and connect Outlook, Apple Mail, Thunderbird or a phone to chosen mailboxes with their own mail-app passwords. Mail sent from an app follows the same limits, suppressions and delivery tracking as the API.
- **AI assistants** — A built-in MCP server at `/mcp` lets ChatGPT, Claude or another assistant set up domains, create addresses, send and read mail with a scoped key. The dashboard's **Copy for AI** button gives an assistant your domains and DNS records without any keys.
- **Hosted mode** — Set `FAY_MODE=saas` for a product page with your own plan cards and footer links, sign-up by email, trials, a free allowance or a pause with an upgrade link when a trial ends, monthly sending limits and an operator console.
- **Operations** — One script installs, upgrades, backs up and restores a server.

IMAP has only the inbox: no folders and no saving sent copies yet. There is no spam filter, virus scanner or billing. Outgoing mail cannot have custom headers. BCC is available from mail apps only.

## Dashboard

| Settle uncertain sends and set up a provider | Control notifications and keys per mailbox |
|---|---|
| ![Sending page](docs/images/sending.png) | ![Mailbox page](docs/images/mailbox.png) |

| Dark mode | Phone |
|---|---|
| ![Inbox in dark mode](docs/images/dark.png) | <img src="docs/images/phone-inbox.png" alt="Inbox on a phone" width="240"> <img src="docs/images/phone-sent.png" alt="Sent mail on a phone in dark mode" width="240"> |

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

The From address comes from the key, so a key cannot send as anyone else. See the [OpenAPI file](openapi.yaml), the [sync client](examples/sync.py) and the [webhook receiver](examples/webhook.py).

## Install

You need a Linux server with Docker, open ports 25, 80 and 443, and a hostname that points to it.

```sh
git clone https://github.com/Hanzla-Double3/faymail.git
cd faymail
./deploy init mail.example.org
./deploy up
./deploy tenant-create "Example" 10737418240
```

Sign in at `https://mail.example.org` with the key that the last command prints. The [deployment guide](docs/deployment.md) covers DNS, sending, your own PostgreSQL, backups and upgrades. To work on the code, follow the [development setup](SETUP.md).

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
