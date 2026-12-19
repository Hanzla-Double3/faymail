# FayMail phase history

**Last verified 19 December 2026.** Phases 1–4 passed local integration tests. The next milestone is Phase 5. No live SMTP provider, public MX server or production bucket was used.

## Phase 1 · Mail transport · Complete

- Configured stock Maddy 0.9.8 with separate inbound and private submission sockets, a persistent queue and generated address tables.
- Built a Rust LMTP receiver and mock SMTP sinks for Resend and SES.
- Verified unknown-recipient and relay rejection, queued delivery after container replacement, mixed recipients, selective retries, live table reload and upstream 451 and 550 handling.

**Evidence** — [Transport suite](tests/transport.py). Successful SMTP submission produced a generic 250 response. Provider message-ID correlation uses FayMail's own identifiers, added in Phase 4.

## Phase 2 · Tenant foundation · Complete

- Added Compose-managed PostgreSQL and an external database URL, migrations, a restricted runtime role and tenant row-level security.
- Added operator bootstrap, TXT ownership checks, mailboxes, tenant and mailbox quota settings, scoped keys, key expiry and revocation, audit records and encrypted per-tenant relay settings.
- Added local disk and optional S3-compatible storage adapters.

**Evidence** — [Foundation suite](tests/foundation.py) and [storage suite](tests/storage.py). Tests used PostgreSQL 17 through Compose, a separate PostgreSQL 16 instance, simulated TXT responses and Adobe S3Mock. Key isolation was tested at the grant and API layers. Sending followed in Phase 4.

## Phase 3 · Receive and synchronize · Complete

- Connected Maddy delivery to PostgreSQL and both raw stores through `faymail receive`. Added MIME parsing, checksum verification, sanitized HTML, raw downloads and decoded attachments.
- Added mailbox-scoped `POST /v1/mail/sync` with string cursors, pagination and stable empty pages. Added message detail, raw MIME and attachment routes.
- Added atomic quota accounting, bounded recovery, retry deduplication, abandoned upload cleanup and a durable event per ready message.

**Evidence** — [Inbox suite](tests/inbox.py) tested the full Maddy-to-API path with both storage backends. It covered Bcc, lost acknowledgements, concurrent duplicates, malformed MIME, tenant and sibling-mailbox isolation, quota races and recovery. Local disk tests also covered corruption, failed writes, cleanup and event counts.

**Operational limits** — The inbox is append-only. Identical raw copies from the same envelope sender to the same mailbox can merge within the 48-hour retry window. The default recovery allowance is 64 MiB per tenant. Administrators release held mail explicitly. Event delivery is pending.

## Phase 4 · Sending · Complete locally

- Added `POST /v1/send` and `GET /v1/send/{id}` with required idempotency keys, text and HTML bodies, up to 50 recipients and a daily recipient limit per tenant.
- Added a durable worker with leases, backoff and a 24-hour expiry. Explicit refusals, temporary deferrals and lost responses have separate outcomes. A tenant admin settles unknown outcomes.
- Added a separate outbound Maddy container generated from encrypted tenant settings. Each tenant and credential version has its own socket and target, with STARTTLS required.
- Added signed Resend webhooks and SES events through SNS, per-recipient delivery state and automatic suppression after hard bounces and complaints.

**Evidence** — [Sending suite](tests/sending.py). It runs the generated Maddy configuration against a fake provider that answers to the real provider hostnames on an internal Docker network. It covered two tenants sharing a provider, concurrent duplicates, 4xx and 5xx replies, a missing STARTTLS offer, dropped responses, worker crashes before and after DATA, credential changes during a submission, forged and replayed callbacks, cross-tenant events and concurrent limit checks.

**Findings** — Maddy 0.9.8 reports a dropped provider connection as `554 Internal server error`. The worker treats this as unknown after DATA. Maddy also ignores signals after its first SIGUSR2 reload, so relay changes use a graceful restart.

**Not yet verified with live accounts**

- Resend and SES accept the generated messages and credentials.
- Resend keeps FayMail's Message-ID and returns it as `message_id` in webhooks. Correlation depends on this. Suppression does not.
- `Resend-Idempotency-Key` prevents a duplicate after a manual retry.
- SES returns the `faymail` message tag through a configuration set, and SNS confirms the subscription.

**Operational limits** — CC, Reply-To, custom headers and attachments are not supported yet. One refused recipient fails the whole message. Finished sends and their idempotency keys are kept indefinitely. After changing relay settings, an operator must run `./relay apply`.

## Remaining roadmap

| Phase | Status | Scope |
|---|---|---|
| 5 · Notifications and UI | Next | Web Push, signed webhooks, retries, mailbox settings, inbox and dashboard |
| 6 · Open-source release | Planned | Deployment hardening, CI, backups and restore testing, abuse controls, release documentation and owner-selected license |

See the [architecture](ARCHITECTURE.md) for release gates and the [setup guide](SETUP.md#7-repeatable-checks) for verification commands.
