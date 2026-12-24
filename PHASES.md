# FayMail phase history

**Last verified 20 December 2026.** Phases 1–7 passed local integration tests. No live SMTP provider, browser push service, public MX server or production bucket was used.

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

**Operational limits** — The inbox is append-only. Identical raw copies from the same envelope sender to the same mailbox can merge within the 48-hour retry window. The default recovery allowance is 64 MiB per tenant. Administrators release held mail explicitly. Phase 5 added event delivery.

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

**Operational limits** — BCC and custom headers are not supported. Phase 7 added CC, Reply-To and attachments, and a later change added reply headers. One refused recipient fails the whole message. Phase 6 added retention for finished sends. After changing relay settings, an operator must run `./relay apply`.

## Phase 5 · Notifications and dashboard · Complete locally

- Added one notification mode per mailbox: off, push or webhook. A database trigger creates one job per destination in the transaction that makes a message ready.
- Added `faymail notify-worker` with leases, backoff, a 24-hour expiry, per-tenant limits, history and replay.
- Added signed webhooks and encrypted Web Push with VAPID. Connections are limited to public HTTPS destinations, checked at connection time, without redirects.
- Added dashboard sessions. Each key is exchanged for its own 12-hour HttpOnly cookie, and revoking the key ends the session.
- Added the dashboard for setup, keys, sending, notifications, inbox, compose and sent mail. It is embedded in the binary and needs no separate web server.

**Evidence** — [Notification suite](tests/notify.py) uses a local HTTPS receiver and covers signatures, push decryption, retries, lost responses, unsafe URLs, expired subscriptions, revoked destinations, tenant isolation and replay. [Dashboard suite](tests/dashboard.py) covers sessions over HTTP, then runs the pages in headless Chromium at desktop and phone sizes.

**Not yet verified live**

- Delivery through a real browser push service. The tests check encryption against the RFC 8291 example and replace the browser's subscribe step.
- The dashboard in Firefox and Safari, or behind a public HTTPS proxy.
- Screen reader use. The pages use labelled native controls, but nobody has tested them with one.

**Operational limits** — Receivers can get an event more than once and must deduplicate by `event_id`. Phase 6 added retention for finished jobs. Changing the master key invalidates every push subscription. Compose in the dashboard sends plain text. Phase 7 added attachments.

## Phase 6 · Open-source release · Complete locally

- Added a one-server deployment with HTTPS through Caddy, inbound SMTP with STARTTLS, read-only containers and separate credentials per process.
- Added backup and restore. A restore checks every message, marks unfinished sends unknown and prevents reused message numbers.
- Added a request limit per client address, SMTP limits and sender checks.
- Added 90-day retention for finished sends and notification jobs, an integrity check, a health check and clean shutdown.
- Added CI, an OpenAPI file that is tested against the routes, example clients, a security policy, a contribution guide and the MIT License.

**Evidence** — [Deployment suite](tests/deploy.py). It installs from a clean checkout with a local PostgreSQL 17 and an external PostgreSQL 16. It covers verified HTTPS and STARTTLS, unknown recipients, relay attempts, unusable senders, least privilege, a full restore, damaged backups and messages, retention, tenant isolation and the request limit.

**Findings** — Maddy only quarantines a sender domain without an MX record by default. FayMail has no junk folder, so the production configuration rejects it. `pg_restore` 17 cannot restore into PostgreSQL 16, so `deploy` uses tools that match the server. Maddy delivers up to 16 messages at once while the receiver accepted 8 and closed the rest, which delayed bursts by a minute. Extra deliveries now wait for a free slot.

**Verified live** — Since 20 December 2026 FayMail has run in production on a public server, with a Let's Encrypt certificate, mail from real senders, an Amazon SES relay and S3 storage.

**Not yet verified live**

- Certificate renewal, which first falls due about 60 days after installation.
- Load beyond the test suites.

**Operational limits** — There is no spam filter, junk folder or virus scanner. The master key cannot be rotated. Received mail cannot be deleted through the API.

## Phase 7 · Attachments, CC and Reply-To · Complete locally

- Added `cc`, `reply_to` and `attachments` to `POST /v1/send`. `to` and `cc` share the limit of 50 recipients, suppressions and the daily limit.
- Added up to 20 attachments per message, 10 MiB together. They wait in PostgreSQL and are deleted once the outcome is final.
- Added limits per tenant: 250 MiB of waiting attachments and four large uploads at once.
- Added Cc, Reply-To and a file picker to compose. The sent page shows them, and Reply uses the sender's Reply-To address.
- Raised the request limit in Caddy to 18 MB and the relay's message limit to 20 MiB. Run `./deploy relay` after upgrading.

**Evidence** — The [sending suite](tests/sending.py) sends a 10 MiB file through the generated relay and compares every byte. It also covers headers, injection attempts, replay, refused and suppressed Cc recipients, both tenant limits and a retry after a lost response. The [dashboard suite](tests/dashboard.py) covers compose, and the [deployment suite](tests/deploy.py) sends the largest file through Caddy.

**Not yet verified live** — Resend and SES with attachments. Both have their own size limits and blocked file types.

**Operational limits** — Attachments are always downloads. Images inside HTML, BCC and custom headers are not supported. Received messages stored before this phase do not show their Reply-To address.

## Replies and delivery feedback · Complete locally

- Added `in_reply_to` and `references` to `POST /v1/send`, and `message_id` to its responses.
- Added a bounce, refusal or complaint reason for each recipient.
- Added an opt-in `send.status` webhook that carries identifiers only.
- Added a display name in From, fixed for each send key.
- Added an optional SES configuration set, named on each message.

**Evidence** — The [sending suite](tests/sending.py) checks the headers at the fake provider, and the reasons and final Message-ID from signed callbacks. The [notification suite](tests/notify.py) covers the webhook, cancellation and retention.

**Not yet verified live** — The Message-ID that Resend and SES deliver. AWS does not document the domain that SES uses.

**Operational limits** — Apart from the configuration set, these options are in the API only. The dashboard does not offer them yet.

## Own proxy and mail server · Complete locally

- Added `FAY_EDGE=own`, which runs FayMail without its Caddy and inbound Maddy, also on upgrades.
- Added `FAY_API_HOST` for a proxy in a container. Public and wildcard addresses are refused.
- Callers beyond the host that send no `X-Forwarded-For` now count against their own address in the request limit.

**Evidence** — `python3 tests/deploy.py own` moves an installation to a separate Caddy and Maddy. It checks the open ports, HTTPS, mail delivery, a receiver restart, an upgrade and the request limit.

**Operational limits** — Caddy and Maddy can only be replaced together. The other mail server must run with FayMail's user ID and decides which senders to refuse. Only Caddy and Maddy were tested.

## Releases and rollback · Complete locally

- Added a workflow that tests a version tag, publishes an image for amd64 and arm64 and creates the GitHub release.
- Added `FAY_IMAGE` in `.env` to run a published image instead of building one.
- Added `FAY_COMPOSE_OVERRIDE` in `.env` for the operator's own Compose file, such as memory limits, applied on every `./deploy` command.
- Added rollback to the previous release without restoring a backup. A migration can declare that older versions no longer work, and they then refuse to start.

**Evidence** — The [foundation suite](tests/foundation.py) covers a newer database and the refusal. The [rollback suite](tests/rollback.py) upgrades a deployment, rolls it back and upgrades it again with mail and queued sends in place.

**Findings** — Cargo decides by file date whether to rebuild. With the shared build cache, building an older version after a newer one could have reused the newer binary. The image build now always recompiles FayMail itself.

**Not yet verified live** — The release workflow, which first runs when a tag is pushed. Until a first release exists, the rollback suite has no earlier version and is skipped in CI.

## Phase 8 · IMAP and SaaS mode · Complete locally

- Added `FAY_ACCESS`. `api` is the default. `api,imap` adds IMAP alongside the API, and the API cannot be switched off. An admin then turns IMAP on per mailbox and issues a `mail:imap` key, which is the IMAP password and opens no HTTP route.
- Added `faymail imap`, an IMAP4rev1 server inside FayMail that reads the same PostgreSQL rows and stored messages. It has one INBOX with shared flags, IDLE, SEARCH, UID commands and EXPUNGE. EXPUNGE deletes the message and returns its bytes to both quotas. In production it listens on port 993 with Caddy's certificate.
- Added `FAY_MODE=saas` with a product page at `/`, sign-up by email link, sign-in by email link and a dashboard at `/app`. Self-hosted mode is the default and unchanged.
- Added a platform operator. `faymail platform-key` issues a platform key for the dashboard's Platform pages. The operator opens or closes sign-up, sets the trial length and the trial and free allowances, and changes any tenant's plan, limits, trial end or suspension.
- Tenants on a plan get limits for storage, daily recipients, mailboxes and domains. They cannot raise them themselves. `maintain` moves expired trials to the free allowance or, since Phase 13, pauses them when free accounts are off. Suspended tenants still receive mail but cannot use keys, sessions or IMAP.
- Platform data stays out of reach of the runtime role. The API reaches it only through narrow database functions.

**Evidence** — The [IMAP suite](tests/imap.py) runs with local storage and with S3-compatible storage. It covers key separation, FETCH, BODYSTRUCTURE, ENVELOPE, SEARCH, flags shared between sessions, IDLE wake-ups, EXPUNGE with quota return, redelivery after an expunge, TLS, the per-mailbox switch, refusals and the failure limit. The [SaaS suite](tests/saas.py) covers self-hosted behaviour, sign-up, existing-account notices, email sign-in, link limits, plan limits, suspension, trial expiry, custom plans and platform sessions with revocation. The [deployment suite](tests/deploy.py) runs IMAP on port 993 with Caddy's certificate as an unprivileged user.

**Findings** — `no-new-privileges` stops a file capability from taking effect, so a service with it cannot bind a port below 1024 even with `NET_BIND_SERVICE`. Caddy already ran without that option. The IMAP service does too and uses a separate copy of the binary that carries the capability, so every other FayMail service keeps `no-new-privileges`. The deployment suite runs IMAP on the real port 993 to prove it. Caddy's ports 80 and 443 are still only tested as high ports.

**Not yet verified live**

- Real mail clients such as Thunderbird, Apple Mail and Outlook against a public server.
- Sign-up and sign-in emails through a real provider.

**Operational limits** — IMAP has only the INBOX. APPEND, COPY, MOVE, folders and custom keywords are refused, so clients cannot save sent copies or drafts on the server. Expunged mail is gone, but the API cursor never moves back. There is no billing. Paid plans are custom plans set by the operator.

## Phase 9 · Sending from mail apps · Complete locally

- Added SMTP submission to the mail-app service: port 465 with TLS from the start and 587 with STARTTLS. AUTH PLAIN and LOGIN take the mailbox address and a mail-app password, and are offered only after TLS outside loopback.
- Mail-app passwords now send unless made with `"can_send":false`. Passwords made earlier stay read-only.
- A message from an app becomes the same content the API stores and goes through the same queue, limits and suppressions. The From header must be the mailbox address. Envelope recipients missing from To and Cc become Bcc, which never appears in the sent headers. Inline images stay inline and the app's Message-ID is kept.
- A failed or bounced message from an app comes back as a "Not delivered" notice in the sender's inbox, threaded under the original.
- The mailbox page shows incoming and outgoing server settings and creates full or read-only passwords.

**Evidence** — The [IMAP suite](tests/imap.py), with local and S3-compatible storage, signs in over TLS, STARTTLS and loopback, refuses wrong and read-only passwords and other senders, queues one job for a repeated Message-ID, rejects a reused Message-ID with other recipients and a Cc missing from the envelope, checks To, Cc and Bcc, the inline image and the kept Message-ID, and receives notices for a failure and a bounce. Unit tests cover the parsing and the MIME the relay receives.

**Not yet verified live** — Real mail apps through a real provider.

**Operational limits** — Sent copies are not stored yet: apps that save to a Sent folder get a refusal. FayMail does not scan outgoing mail for spam.

## Phase 10 · Plans on the product page · Complete locally

- The operator writes up to four plan cards for the product page in the platform console: name, price, period, summary, features, button text and link, and whether to highlight it. A card without a link leads to the sign-up form. A note goes under the cards. Without cards the page keeps showing the trial and free allowances.
- The operator adds footer links such as terms and privacy. Links must be `https://` addresses or paths on the same site.
- Tenants can have a monthly recipient limit beside the daily one, counted per UTC calendar month. Trial and free allowances can set one, and the operator can set one for any tenant. API sends over it get `429 monthly_recipient_limit`; mail apps get a permanent refusal.
- The dashboard overview shows recipients this month when a limit is set. The tenant list in the console shows each tenant's count.

**Evidence** — The [SaaS suite](tests/saas.py) refuses unsafe links, empty names, too many cards or features, unknown fields and negative limits, and checks the cards, note, links and monthly allowances on `/v1/info`, the free allowance's monthly limit after a trial ends and the tenant list's count. The [sending suite](tests/sending.py) fills a monthly limit, is refused at it and sends again once the month changes.

**Operational limits** — Prices are display text. FayMail does not charge; the operator sets each paying tenant's limits.

## Phase 11 · Send-only addresses · Complete locally

- A mailbox can be created with `"receives": false`. It sends like any mailbox, for sign-in codes, reports and notifications, but has no inbox and no storage limit.
- Send-only addresses are left out of the recipient table, so the edge refuses mail for them, and the database's recipient lookup skips them too. They still appear in their provider's sending table.
- They take `mail:send` keys only. Read keys, mail-app passwords, IMAP and a storage limit get `409 send_only_mailbox`. They do not count toward a plan's mailboxes. Plans cap them separately: the operator sets a cap for trial and free accounts (10 by default) and can change it per tenant.
- The dashboard asks for the type when creating an address, marks send-only addresses in the list and shows only keys and the on/off switch on their page.

**Evidence** — The [foundation suite](tests/foundation.py), with local and external PostgreSQL, refuses a storage limit, read keys, mail-app passwords and a later storage limit on a send-only address, sends access with a send key, and checks the exported recipient and provider tables and the recipient lookup. The [SaaS suite](tests/saas.py) checks that the two caps are separate.

**Operational limits** — An address cannot change type after it is created. Replies to a send-only address bounce, so apps should set Reply-To when people may answer.


## Phase 12 · AI assistants · Complete locally

- `POST /mcp` serves the Model Context Protocol over streamable HTTP, stateless, with JSON answers and 202 for notifications. `GET /mcp` returns 405 because the server sends no event stream. It accepts protocol versions 2025-11-25, 2025-06-18 and 2025-03-26.
- A FayMail key is the Bearer token. Admin keys get domain, mailbox and key tools; send keys send and check status; read keys list and read mail. `create_key` is marked sensitive and `revoke_key` destructive, so clients ask before running them. Each tool calls the REST route with the caller's key inside the process, so plan limits, suppressions, idempotency and the audit trail are the same as over HTTP. Sending makes an idempotency key when the assistant gives none.
- Domain tools return the records to add: the `_faymail` TXT record while unverified and the MX record when `FAY_MX_HOST` is set. Messages come back as text without HTML, and the server's instructions tell the assistant to treat mail as data.
- Requests with an `Origin` header must come from `FAY_PUBLIC_URL`. There is no CORS.
- `faymail mcp --url URL` is a stdio bridge for desktop apps. It reads the key from `FAYMAIL_KEY`, forwards each message and stops when the key is refused.
- The dashboard's **Copy for AI** button, on the Domains page and the setup checklist, copies a prompt with the account name, domains, exact DNS records, addresses, the API and MCP URLs and short API notes. It holds no keys. The Domains page now also shows the MX record.

**Evidence** — The [MCP suite](tests/mcp.py) checks the handshake, version negotiation, the origin and key checks, tool lists per scope, annotations, adding and verifying a domain with its records, creating mailboxes, send-only addresses and keys, refusal through the REST rules, immediate effect of revoking a key, and the stdio bridge. A local browser check copied the prompt and confirmed that no key appears in it.

**Operational limits** — Not yet tried with live assistant clients. Tool output is limited to 4 MiB. The bridge does not start sessions or streams; it relies on the server being stateless.

## Phase 13 · Paused accounts · Complete locally

- When a trial ends and free accounts are off, `maintain` pauses the account instead of suspending it. `paused_until` marks the end of a grace period, 30 days by default and set in the platform settings.
- A paused account can sign in, view every page and, during the grace period, read mail over the API, the dashboard and IMAP. Sending, through the API, mail apps or MCP, and every change return `402 account_paused`. After the grace period, reading and IMAP stop and the receiver defers new mail with 451, so senders retry and finally get a bounce. Nothing is deleted.
- The dashboard shows a banner on every page of a paused account with an Upgrade button. The button leads to the operator's upgrade link with `?tenant=` and the account's ID. `GET /v1/me` and the session list carry the pause.
- The owner is emailed a week before the trial ends, a day before and when the account pauses. The API sends these with the system send key every ten minutes. Each notice has its own idempotency key and is recorded, so it is sent once.
- A new plan, a later trial end or `paused: false` ends the pause. `paused: false` is refused for a trial that has ended. The platform console shows a Paused badge, the grace period and, when it applies, an End pause button.

**Evidence** — The [SaaS suite](tests/saas.py) checks the settings validation, both notices before the end and the one at the pause, reading during the grace period, 402 for sending, changes and new keys, the refusal of `paused: false` on an ended trial, reading stopping after the grace period, and the ways a pause ends. The [IMAP suite](tests/imap.py), with local and external PostgreSQL, checks IMAP during and after the grace period and the 451 for new mail. A local browser check took the banner at 1280 and 390 pixels without overflow.

**Operational limits** — Accounts that earlier releases suspended at the end of a trial stay suspended. Deferred mail waits in the edge queue until it bounces, so it uses disk there. Notice emails need `FAY_SYSTEM_SEND_KEY`.

## Phase 14 · Deleting paused accounts · Complete locally

- Deletion is off by default. The operator turns it on with **Delete after days** (31 to 3650, counted from the pause) in the platform settings.
- A paused account's owner is emailed a week before its reading period ends, when the grace period is longer than a week. With deletion on, the owner is also emailed 30, 7 and 1 day before deletion. The first warning fixes the date, at least 30 days away, so a later setting change never shortens the notice. Deletion comes no sooner than a day after the last warning.
- Only paused trial accounts that are not suspended are deleted. A new plan, a later trial end or `paused: false` cancels the warnings and the date.
- `maintain` first suspends the account and turns its mailboxes off, so nothing new arrives. It then removes each stored message, then every row of the account in one transaction. It waits when a message is still uploading or stored in a backend that is not configured. An account being deleted cannot be changed through the platform API.
- The API then emails the owner that the account was deleted and forgets the address. The dashboard banner, `GET /v1/me` (`paused.deletes_at`) and the platform console show the deletion date.

**Evidence** — The [SaaS suite](tests/saas.py) checks that only the reading notice is sent while deletion is off, the setting's range, the 30-day minimum, cancellation by a plan change, the 30, 7 and 1-day warnings, the day's wait after the last warning, removal of the stored message and of the account from every table with a `tenant_id` column, and the final email.

**Operational limits** — Accounts with relay settings need `./relay apply` afterwards to drop their relay block; `maintain` prints a reminder. Accounts paused before this release are warned on the next notice run; their date is at least 30 days later. Copies kept by object versioning or backups expire on their own schedule.

## Phase 15 · Sending holds and new-account ramp · Complete locally

- The operator can hold an account's sending when too many of its recipients bounce or complain. **Hold at hard bounces, %** and **Hold at spam complaints, %** are off until set. Each check counts recipients of sends from the last 7 days, or since the last release, once there are at least 50 (**Recipients before checking**). The complaint check also needs 2 complaints (**Complaints before checking**). Only permanent bounces count, and `not-spam` reports do not.
- A hold stops sending only. The API and mail apps refuse new mail with `403 sending_held`, and queued mail waits. Receiving and reading keep working. The dashboard shows a banner with the numbers, and the owner is emailed. An automatic hold is also emailed to **Alert address**.
- The tenant's page in the platform console shows its last 7 days, holds or releases sending, and lifts the ramp. Releasing restarts the count, so the same bounces cannot hold an account twice.
- New accounts can ramp up. With **Ramp-up days** set, an account's daily limit starts at **First week's daily limit** (100 by default) and doubles every week until the ramp ends. The account's own daily limit still applies when lower. The overview shows the lower limit. Only accounts made after the ramp is turned on are covered, so existing accounts keep their limits.

**Evidence** — The [SaaS suite](tests/saas.py) checks the ramp and lifting it; that nothing is held while off; the bounce threshold with soft bounces ignored; the `403` refusal; that queued mail is not claimed while held; both emails; the console's numbers; release restarting the count; the complaint threshold with `not-spam` ignored and the 2-complaint minimum; and that an operator hold emails only the owner.

**Operational limits** — Holds run only in hosted mode (`FAY_MODE=saas`). Emails need the system send key. Rates depend on provider callbacks, so a tenant without them is never held for bounces. Sends older than `FAY_RETENTION_DAYS` are gone, so a retention under 7 days shortens the window. The numbers are FayMail's own and separate from any provider's enforcement.

## Phase 16 · Platform sending through Amazon SES · Complete locally

- An operator can let tenants without relay settings send through the operator's own SES account. Each FayMail tenant becomes an SES tenant with its own suppression list and reputation, so SES pauses one tenant instead of the whole account. See [the deployment guide](docs/deployment.md#send-for-your-tenants-through-your-own-amazon-ses) for the IAM policy and settings.
- Each verified domain becomes an SES identity with Easy DKIM. The dashboard and AI assistants list its three DKIM records, and the domain shows **Sending: waiting for DKIM** until SES finds them. Until then sends get `409 sending_domain_pending` (`451 4.7.0` from mail apps). A domain that is already an SES identity outside FayMail is never used or removed.
- Mail carries the SES tenant, the shared configuration set and message tags naming the send and the tenant. Events arrive on one SNS topic and are matched under that tenant like any other.
- When SES pauses a tenant, FayMail holds its sending with reason `provider` and SES's cause, and emails the owner and **Alert address**. SES lifting the pause releases only that hold.
- Deleting a domain or an account removes what FayMail made in SES.
- The new-account ramp now starts when it is turned on, so it never covers accounts made before.

**Evidence** — The [sending suite](tests/sending.py) runs a fake SES API and checks the SES tenant and its configuration set, the tagged identity, the DKIM records in the dashboard, `sending_domain_pending`, the platform login and headers through the real relay, platform events with topic pinning and tenant tags, a pause holding and its end releasing only itself, a foreign identity marked as a conflict and left alone, and cleanup after deleting a domain and an account. The [SaaS suite](tests/saas.py) checks that the ramp leaves older accounts alone.

**Operational limits** — Not yet tested against a live SES account. Pauses are read every 10 minutes (`FAY_SES_STATUS_SECONDS`) and the sync runs every minute (`FAY_SES_SYNC_SECONDS`). Only one region and one configuration set are supported.

## Phase 17 · Batch sending · Complete locally

- `POST /v1/send/batch` queues up to 100 messages from the key's mailbox in one request, for reminders, reports and other mail that goes to many people one by one. Each message has the same fields and checks as a single send, except attachments.
- The batch is queued whole or not at all. An error names the failing message, as in `{"error":"daily_recipient_limit","index":2}`, and limits count the whole batch.
- Message `n` gets the idempotency key `{key}/{n}`. Repeating a batch returns the same jobs, and changing one message returns `409 idempotency_key_reused` with its index.

**Evidence** — The [sending suite](tests/sending.py) checks the key and scope, empty, oversized and malformed batches, an invalid message and an attachment by index, delivery of each message with its own Cc, HTML and Reply-To, replay, per-message keys, a changed message, and that a suppression or the daily limit in the last message queues nothing and spends nothing.

**Operational limits** — A batch body may be 3 MiB. Messages are queued in order in one transaction, so a batch holds the tenant's sending lock for its length.

## Phase 18 · Operator-managed sending · Complete locally

- In hosted mode the operator owns sending providers. A tenant's Sending page shows who sends its mail (the service, or a provider the service set up for it) and keeps its limits and blocked addresses. Changing the provider or its delivery reports returns `403 managed_by_operator`.
- The console's tenant page shows the tenant's provider, gives it its own Resend or SES account, replaces its credentials, moves it back to the service's sending, and saves its delivery reports. Each change is audited with the operator as actor. Activate provider changes with `./deploy relay`.
- Limits belong to the operator too: in hosted mode a tenant's storage and daily limits are read-only, and changing them returns `403 managed_by_operator`, also for tenants the operator made. The operator sets them on the tenant's console page.
- The operator can change an account's owner email from its console page. The address is stored in lower case, must be unused, and the change shows in the account's Activity.
- Platform settings starts with a **Server** card: the mode, where mail is stored, and whether platform sending, its delivery reports and automatic domain setup are on.
- Self-hosted servers are unchanged: the admin sets the provider as before.

**Evidence** — The [SaaS suite](tests/saas.py) checks the refusals and the overview flags, key and tenant checks on the console routes, a provider set, removed and set again, callbacks with their registration path, that no credential comes back, the audit trail, owner email changes, and the server card. The [dashboard suite](tests/dashboard.py) covers the self-hosted Sending page.

See the [architecture](ARCHITECTURE.md) for release gates and the [setup guide](SETUP.md#10-repeatable-checks) for verification commands.

## Phase 19 · Self-hosted Server page · Complete locally

- On a self-hosted server each tenant's dashboard has a **Server** page: where mail is stored, whether mail apps and platform sending are on, the tenant's own provider, and the commands that apply changes (`./deploy relay`, `./relay apply`, `./deploy up`). It points the admin to the operator console for server-wide settings.
- The Sending page shows whether the saved provider is running: **Waiting for relay restart** until `./relay apply` or `./deploy relay` starts the relay with the current credentials. The API reports this as `relay_active` in `GET /v1/admin` and in `GET /v1/admin/server`.
- In hosted mode the page is hidden and `GET /v1/admin/server` returns `403 managed_by_operator`, because it shows the operator's setup.
- Signing in to the operator console still uses the platform key with **Add another key**; both stay signed in together.

**Evidence** — The [sending suite](tests/sending.py) checks the server summary before any provider, `relay_active` false after saving and true once `./relay apply` runs, that no credential comes back, and that a mailbox key is refused. The [SaaS suite](tests/saas.py) checks the hosted refusal. The [dashboard suite](tests/dashboard.py) renders the page at desktop and phone widths.

## Phase 20 · Password sign-in · Complete locally

The first of four steps that replace pasted keys as the way people sign in. API keys stay for programs.

- People sign in with an email address and password. One sign-in opens every tenant the person runs and, for operators, the console, side by side as before.
- `faymail invite EMAIL [--operator] [--tenant ID]... [--print]` adds a person and emails (or prints) a link to choose a password. It works once, within 7 days.
- Passwords have 12 to 128 characters. The 10,000 most common passwords of that length are refused, and so are passwords containing the address. They are stored as argon2id hashes.
- **Forgot password?** emails a one-hour link. A new password ends the person's other sessions.
- Ten wrong passwords in 15 minutes lock the sign-in for 15 minutes. Each client address gets 60 attempts an hour. Failures are logged for fail2ban without the address.
- The console lists who signs in and when they last did; a tenant's Activity names the person instead of a key prefix.
- `FAY_KEY_SIGNIN=off` turns off pasting keys into the sign-in page. It stays on until everyone has a password.

Next: mailbox users with the same password for mail apps (L2), email-code two-step sign-in (L3), and hosted sign-up with a password (L4).

**Evidence** — The [SaaS suite](tests/saas.py) checks invitations, link use and reuse, every password rule, sign-in for both a tenant and the console, case-insensitive addresses, that the bound keys stay out of the key list and cannot be revoked as keys, lockout, reset by email, sessions ending on a new password, and `FAY_KEY_SIGNIN=off`. The [dashboard suite](tests/dashboard.py) signs in with a password in the browser, chooses a password from a link and checks the sign-in, key and reset pages at desktop and phone widths. Unit tests cover the password rules and hashing.

## Phase 21 · People and mailbox users · Complete locally

Step two of the login rework.

- A **People** page lists who signs in to a tenant. Admins add other admins by email, and mailbox users who sign in as a mailbox's address.
- A mailbox user's password also signs in IMAP and SMTP for that mailbox. Wrong passwords there count toward the same lock as the dashboard. Mail-app keys never open a browser session.
- New people get a link to choose a password. It is emailed to the recovery address, or the sign-in address without one. When the server cannot send mail and the person signs in nowhere else, the link is shown to the admin once instead. **Send password link** only ever emails.
- **Forgot password?** for a mailbox goes to its recovery address.
- **Your account** changes the person's password (which signs them out everywhere) and recovery address (which needs the password and tells the old address).
- Removing a person takes away their access to this tenant only.
- Also fixed: link requests cleaned up every link older than a day, which would have cut invitation links short.

**Evidence** — The [IMAP suite](tests/imap.py) signs in to IMAP and SMTP with a mailbox user's password, refuses it for another mailbox and after removal, and adds the person back without a new link. The [SaaS suite](tests/saas.py) covers adding admins and mailbox users, links at recovery addresses, refusals, removing others but not oneself, account settings with the current password, the notice to the old recovery address, and a password change ending sessions. The [dashboard suite](tests/dashboard.py) adds a mailbox user and changes a recovery address in the browser, and renders both pages at both widths.

## Phase 22 · Two-step sign-in · Complete locally

Step three of the login rework.

- **Your account** turns on two-step sign-in. After the password, a six-digit code goes to the recovery address, or the sign-in address without one. It works once, within 10 minutes. Turning it on needs the password and a code, so a mistyped address cannot lock anyone out.
- Ten single-use backup codes are shown once, to copy or download. They finish a sign-in when no code arrives. **Make new backup codes** replaces them.
- Five wrong codes end a challenge, and wrong codes count toward the same lock as wrong passwords. At most five codes are sent per person and hour; after that only backup codes work until the hour passes.
- It protects dashboard sign-in only. Mail apps keep using the password, and the page says so.
- A password reset link no longer signs in past the second step.
- Admins can turn it off for people who sign in to their tenant alone, which is audited. The operator can turn it off for anyone from the console. The person is emailed either way, and when they turn it off themselves.
- It is available when the server can send mail (`FAY_SYSTEM_SEND_KEY`).
- Also fixed: since mail-app passwords arrived in Phase 21, every IMAP or SMTP login with a password ran a 19 MiB hash, and the memory was kept afterwards. Wrong passwords from many addresses at once could grow the IMAP process past its memory limit. Now each process runs at most two checks at a time, in two reused buffers.
- Also: behind Cloudflare or another CDN, the bundled Caddy takes the real client address from `FAY_CLIENT_IP_HEADER`, trusted only from `FAY_TRUSTED_PROXIES`, so sign-in and request limits apply per client and not to the CDN's shared addresses. Without them nobody is trusted. The deployment guide shows the same settings for your own proxy.

**Evidence** — The [SaaS suite](tests/saas.py) turns it on with a confirmation code, signs in with emailed codes and with loosely typed backup codes, refuses a reused backup code, ends a challenge after five wrong codes, stops sending past five codes an hour while backup codes still work, stops a reset link at the second step, renews backup codes, and checks the admin reset (refused for someone who also runs another account), the operator reset, turning it off oneself, and each notice email. The [dashboard suite](tests/dashboard.py) checks that the account page says it is unavailable without system mail. A unit test covers reading codes and backup codes. The [IMAP suite](tests/imap.py) sends 96 wrong passwords from 48 addresses at once and checks that the process stays under 120 MiB; before the fix one such wave took it past 600 MiB. A unit test checks that hashes made before and after the change verify both ways.

## Phase 23 · Hosted sign-up with a password · Complete locally

The last step of the login rework. Sign-up stays closed on hosted servers until the owner opens it.

- The sign-up link now asks for an account name and a password. The owner then signs in with that password like everyone else, with optional two-step sign-in. No key is shown at sign-up.
- Admin keys for programs come from the Keys page: an admin signed in with a password types it again, and the key is shown once. Pasted keys cannot make them.
- Someone who already signs in here confirms their current password instead, and the new account opens next to their others.
- Sign-in links by email are gone. Owners who signed up before get a sign-in with no password yet; **Forgot password?** emails them a link to choose one.
- Operators already have two-step sign-in from Phase 22, since it belongs to the person.

**Evidence** — The [SaaS suite](tests/saas.py) signs up with a new password, refuses weak ones and a reused link, signs in later with the password, checks that the email sign-in route is gone and the existing-account notice points to the password, and adds an account for someone who already signs in (refusing a wrong password). It creates an admin key from the owner's session and refuses a wrong password, a pasted-key session, a bearer key and no session. In a real browser it checks that the sign-in page offers no **Sign up** while sign-ups are closed and no API-key sign-in when `FAY_KEY_SIGNIN=off`. The owner backfill was run twice on a disposable database: one identity without a password and one bound admin key per owner, skipping accounts being deleted.

## Phase 24 · Platform sending through Resend · Complete locally

Operators can send platform mail through their own Resend account instead of Amazon SES. SES stays the default and the recommended choice for many tenants.

- `FAY_PLATFORM_PROVIDER=resend` with a full-access key for the Domains API, an optional sending-only key for SMTP and the webhook's signing secret, each in a file under `.local` that only the FayMail user can read. FayMail and `./deploy` refuse files others can read, and refuse SES and Resend settings together.
- Each verified domain of a tenant on platform sending becomes a Resend domain with tracking off. The Domains page shows Resend's DKIM and SPF records, and the domain sends once Resend has verified them.
- Delivery reports, bounces and complaints arrive on one platform webhook and feed the existing suppressions and holds. Events find their send by FayMail's Message-ID and only ever match tenants on platform sending.
- Resend does not keep tenants apart: one tenant's bounces and complaints count against the whole Resend account. The console's Server card says so, and so does the deployment guide. On Resend, Platform settings cannot be saved with both sending holds off, and the Sending holds card warns until one is set.
- Resend's plans limit domains. A refused domain shows as on hold to the tenant, emails the operator's alert address once and is tried again hourly.
- Rate limits: the domain sync waits as long as a 429 asks and stays under ten calls a second. SMTP refusals for a rate limit or quota are retried instead of failing the message.

**Evidence** — The [sending suite](tests/sending.py) moves the same server from SES to Resend against a fake Resend API: it checks that a world-readable key file and mixed SES and Resend settings stop the API, that the relay sends with the sending-only key, that domains are created in the chosen region, verified, shown with their records and only then send, that webhook events need the platform signature and do not reach tenants with their own provider, that two 429s delay the sync without losing a domain, that settings cannot leave both holds off, that the records shown are the ones Resend returns for the chosen region, that a refused domain alerts once across retries and is added when room appears, that an unrecorded create is adopted, that a domain already in the account is never used or deleted, and that deleted domains leave Resend. The [deploy suite](tests/deploy.py) checks the `.local` and file mode rules. Unit tests cover reading Resend's domains and Retry-After, private key files, and retrying rate-limit replies.

## Phase 25 · Budget packs · Complete locally

Accounts on a paid plan can let FayMail raise a limit instead of stopping at it, up to a monthly cap their owner agrees to. Off until the operator turns it on. Prices and the consent wording are placeholders until the owner decides them.

- At the monthly recipient limit, FayMail adds a pack of recipients and the send goes through. When storage is full, it adds a pack of storage and new mail is delivered instead of held.
- The cap counts packs of both kinds each calendar month (UTC). Past it, the account stops at its limits as before.
- Only a person signed in to the dashboard can turn packs on or change the cap: the account's owner, or any admin if the operator allows. They tick a box agreeing to a sentence that names the pack sizes and prices and, when both prices are set, the most a month can cost (also shown under the cap); FayMail stores that sentence with who and when, and emails the owner about every change.
- Storage packs renew each month while the space is used. When the cap does not cover them, the account goes back to read-only over its storage: new mail is held, nothing is deleted, and the owner's email says so.
- Owners get a daily summary of new packs and an email when the cap is reached.
- FayMail never charges. Each pack is recorded with the operator's price label, and `GET /v1/platform/packs` lists a month's packs for the operator's billing system. Reading it from the billing service is a follow-up on the billing side.

**Evidence** — The [SaaS suite](tests/saas.py) checks that packs are refused while the operator has them off and on a non-paid plan, validates the operator's settings, refuses a program key, a missing consent and an admin who is not the owner, turns packs on as the owner and checks the stored sentence and the owner's email, sends four messages past the monthly limit on two packs and refuses the fifth, checks the cap and summary emails and the billing listing, adds a storage pack for held mail, renews storage packs within the cap at a new month, holds mail past it with the read-only notice, and turns packs off. Unit tests cover the consent sentence and the notice texts.

## Phase 26 · Folders and a Sent folder · Complete locally

Mail apps can file mail into folders, and copies of what the API sends can be kept. This is the first step of moving a mailbox to FayMail; importing from another server comes next.

- Receiving mailboxes start with Sent, Drafts, Archive, Junk and Trash, marked with their special use so mail apps pick them up. Apps can create, rename, delete and subscribe to their own folders, nested with `/`, up to 500 per mailbox.
- APPEND saves a message with its flags and date, COPY stores each message again, and MOVE copies, then expunges, reporting EXPUNGE to every open session. UIDPLUS answers name the new UIDs. Each copy counts toward storage like new mail; past the limit the command fails with OVERQUOTA and leaves no partial copy. Uploads may be 25 MiB.
- Deleting a folder deletes its mail and returns the storage. Special folders and the INBOX cannot be renamed or deleted.
- The API stays INBOX-first: sync and webhooks see only the INBOX, so mail filed away or saved by an app never reaches an integration twice. `GET /v1/mail/folders` lists the folders with counts, and `GET /v1/mail?folder=` lists one.
- When a mailbox keeps sent copies, the send worker stores each accepted API send in Sent once, without provider headers. A full mailbox skips the copy, since the message has already left. Mail apps save their own copies, so mail sent from them is not copied. Mailboxes that use mail apps start with copies on; others turn them on from the mailbox page.
- The web inbox lists each mailbox's folders in the sidebar with unread counts, and marks the open one; the menu on small screens does the same. Each mailbox folds away and folders people made fold under "Folders", remembered in the browser; the open mailbox always shows. Opening a message marks it read. The reader can archive, move to any folder, mark unread and delete to Trash; in Trash, delete for good. A "New folder" entry creates folders, and folders people made can be renamed or deleted from their header. Sent and Drafts show the recipient instead of the sender. The page that lists API sends with their delivery status is now called Send log, so only the folder is called Sent.
- A move keeps the message whole and takes the original's storage in the same transaction, so moving works in a full mailbox, from mail apps and the API alike. The API can move a message (`POST /v1/mail/{id}/move`), mark it read or unread (`PUT /v1/mail/{id}/seen`), delete it from Trash (`DELETE /v1/mail/{id}`), and create, rename and delete folders. Mail apps see each change at once.
- Mail in Trash is deleted after `FAY_TRASH_DAYS` days, 30 by default and counted from when it was moved there; 0 keeps it.

**Evidence** — The [IMAP suite](tests/imap.py), with local and S3 storage, lists the special-use folders, creates nested folders and refuses clashes and bad names, checks STATUS, LIST patterns and LSUB, copies with COPYUID and counts the storage, keeps copies out of the API and its events, moves with the date and flags kept and EXPUNGE in both sessions, appends with flags and a date, expunges inside one folder, refuses APPEND and COPY past the quota with nothing left behind, renames a folder with its children and contents, protects special folders, and returns storage when a folder is deleted. The [sending suite](tests/sending.py) checks that nothing is copied while copies are off, that an accepted send is copied once with Cc and HTML and no provider headers, stays out of the INBOX, and is skipped when storage is full. The IMAP suite also creates, renames and protects folders over the API with names mail apps read, moves a message with a new ID while an IMAP session gets its EXPUNGE, marks it read and unread, deletes only from Trash, moves in a full mailbox from the API and over IMAP, and empties Trash of mail older than 30 days. The [dashboard suite](tests/dashboard.py) opens folders from the sidebar with the open one marked, reads a message and marks it unread, moves it, deletes it to Trash and for good, creates, renames and deletes a folder, uses the menu on a phone-sized screen, and turns sent copies on and off. Unit tests cover the folder name rules, modified UTF-7, the new commands and dates, and uploads that end in a line break. Real mail clients are still to be tested.

## Phase 42 · Bounce holds in two stages · Complete locally

A handful of mistyped addresses could stop all mail of an account, its sign-in codes too.

- Over the operator's bounce limit, only normal mail is held. Urgent sends go on. The owner and the operator are emailed at once.
- At twice the limit with at least 20 bounces, everything is held, and both are told again. Complaints, a pause by SES and the operator's own hold stop everything at once, as before.
- The operator gets a daily alert while all accounts on the operator's own provider are together above the limit. It holds nothing.
- A recipient whose domain does not exist (`no_such_domain`) or takes no mail (`domain_takes_no_mail`) is refused when the send is made, over the API, in batches and from mail apps. A DNS failure or delay lets the mail pass.

**Evidence** — The [hosted suite](tests/saas.py) goes through both stages, the operator's step from the first to a full hold, complaints on top of the first stage and the service alert. The [sending suite](tests/sending.py) checks the domain refusals with a stand-in for DNS.

**Operational limits** — Bounces are known only as fast as the provider reports them and holds are checked every five minutes, so a burst can pass the limits before a hold starts.

## Phase 41 · Sending speed and urgent mail · Complete locally

One account's mail went out two at a time, first come first served, so sign-in codes waited behind a newsletter.

- `FAY_SEND_WORKERS` and `FAY_SEND_PER_ACCOUNT` set how much is sent at once. The defaults are what earlier releases did: 4 and 2.
- `FAY_PLATFORM_SEND_PER_SECOND` keeps the operator's own SES or Resend below its limit, counted in recipients for all accounts together. Off by default.
- `"priority": "urgent"` on the send API, in batches and over MCP puts a message before the account's other waiting mail. Only for one recipient, and not for mail with an unsubscribe link. FayMail's own codes and links are urgent.
- Large messages share a memory budget, so 16 at once with 10 MB of files fit in 128 MB. Before, four at once did not.
- Accounts take turns by the number of messages in progress, so neither a queue nor many urgent sends of one hold up another.

**Evidence** — The [sending suite](tests/sending.py) runs a provider that needs a second for each message: codes pass a queue of 40, a second account is served meanwhile, the places per account are never exceeded and the last one stays free for codes, and platform sending keeps to its rate.

**Operational limits** — The rate holds for one send worker process. Real SES speed was not measured.

## Phase 40 · DNS setup in two steps · Complete locally

People verified a domain and thought they were done, because the sending records appeared only afterwards and nothing asked for them.

- The domain card shows the steps **1 Verify domain, 2 Add records, done**. Step 2 opens by itself after step 1, within seconds, and each record says whether DNS has it.
- One list from the server (`GET /v1/admin/domains/{domain}/records`) feeds the dashboard, Copy for AI, the MCP tools (new: `check_domain`) and the reminder.
- DMARC is recommended when neither the domain nor a parent has a record. An existing one is shown and kept. SPF is shown as not needed where that is true, and nobody is told to add a second record.
- A banner stays on the overview and Domains pages until sending is on. The owner gets one email an hour after verifying if records are still missing, once per domain and never for domains verified before the upgrade (migration 0038).
- Domain Connect has a separate `dmarc` template in the code. Nothing is published.
- A failed DNS lookup is shown as "Could not check", never as missing. An MX record with another name of the same server counts as found.

**Evidence** — The [domains suite](tests/domains.py) covers the list, lookups, the reminder and both themes of the page in a browser. The [connect](tests/connect.py) and [MCP](tests/mcp.py) suites cover the DMARC link and the tools.

**Operational limits** — DNS answers in the tests come from a stand-in. SES and Resend decide on their own when a domain may send, which can be later than the page finds the records.

## Phase 39 · Auto-forward · Complete locally

A mailbox passes its new mail on to other addresses. Off until an admin adds one. The [guide](docs/forwarding.md) explains what is forwarded and how it looks.

- A mailbox of the same account gets mail directly. Any other address must confirm once through an emailed link; opening the link changes nothing, and the same link stops it later or declines for good. At most 5 addresses for a mailbox. An address that has not confirmed is asked once a day; one that has can be asked for the account's other mailboxes at once.
- The copy comes from the forwarding mailbox with answers to the original's author. The body is unchanged. Signatures, provider headers and unsubscribe links of the original are left out.
- Mail stays when it failed or lacks the sender checks, is marked as spam, came through the catch-all, is a bounce, or was forwarded before. A message that comes back is recognised by its sender too, so a server on the way that removes our header does not start a loop.
- Without a kept copy, mail moves to Trash only when every address has it. Mail that was already there stays.
- Hosted servers allow outside addresses only for accounts the operator chose, because there is no spam filter yet. The worker checks the switch again right before sending.
- 500 outside forwards a day for a mailbox (`FAY_FORWARD_DAILY`), within the account's own limits. A hard bounce or complaint pauses the address. The owner is emailed about new addresses, copies no longer kept, pauses, stops and limits.
- Migration 0037 adds three tables with row security and one that the runtime role cannot read. After a rollback the earlier release forwards nothing and leaves waiting forwards alone; they go on after the next upgrade if less than a day has passed.

**Evidence** — The [forwarding suite](tests/forwarding.py) delivers over LMTP and reads what reaches a fake provider: consent, headers, the identical body, loops with and without our header, eight kinds of mail that stay, copies kept and not kept, the switch while mail is queued and at the confirmation, limits, bounce, stop, decline, notices and hosted mode. The [dashboard suite](tests/dashboard.py) sets it up, confirms and stops it in a browser.

**Operational limits** — Not tried with real providers or with Gmail and Outlook as recipients. The mailbox's domain needs working DKIM and DMARC, or forwards land in spam. SES replaces the Message-ID, so the original's is kept in References.

## Phase 38 · Sign-up invites · Complete locally

The operator of a hosted service can let one person sign up before it opens to everyone, for example to try the real sign-up.

- `faymail signup-invite create EMAIL` prints a link once; `list` shows every invite with its state and the account it made; `revoke ID` ends one. There is no route or console page for it. A new invite for an address replaces its earlier one.
- The invite works for that exact address, for one account, within 7 days. The database keeps a digest. The person types the address on `/app#/invite/…` and then goes through the same email, password page, trial and limits as everyone else.
- It is checked when the link is requested and again when the account is made. A wrong, used, expired or revoked invite and another address all get `signups_closed`, the answer without an invite, so nobody can learn who is invited.
- Migration 0036 adds a table that the runtime role cannot read. The new account's audit log records the invite. Invites are deleted 90 days after they expire.

**Evidence** — The [hosted suite](tests/saas.py) signs up with an invite while sign-up is closed, compares the answers for no invite, a made-up one, another address, used twice, expired, revoked and replaced ones, revokes one after its email went out, and opens the page in a browser.

## Phase 37 · Replies only · Complete locally

A key for an AI assistant that can answer the people who write, and nobody else. Anyone can send mail to a mailbox, and a hostile message could otherwise trick an assistant into passing on what it has read.

- A key with the scope `mail:reply` reads its one mailbox. It sends only answers: `answers` on `POST /v1/send`, or `in_reply_to` on the MCP tool, names the received message, and the one recipient is its Reply-To or else its From address. Other recipients, Cc, a Reply-To of its own and batches are refused by the server. It cancels only sends of its own. On the Keys page **Replies only** is ticked when **Read and send mail** is chosen.
- It does not answer automatic replies (`Auto-Submitted`), bounces (an empty return path or a delivery report), mailing lists (`List-Id`, `Precedence`), no-reply addresses or its own address.
- In 24 hours it answers one message at most 5 times and one address at most 20 times, counted for the mailbox. The second limit is needed because two programs writing to each other make a new message each time. Its mail also says `Auto-Submitted: auto-replied`, so well-behaved programs, other reply keys included, do not answer it.
- `answers` works with every key that may read, and sets the thread. With `mail:read_send` the recipient stays free.
- `GET /v1/mail/{id}` and `read_message` return `authentication`: the SPF, DKIM and DMARC results of this server's mail edge, or null. Only a header above the edge's own Received line counts, since a sender can write one too. It must also carry the edge's own name (`FAY_EDGE_HOSTNAME`), so imported mail gets null and mail moved to a folder keeps its results.
- Migration 0035 allows the scope and records on a send which message it answers. The scope is new rather than a flag, so 0.1.32 refuses such a key after a rollback instead of letting it write to anyone.

**Evidence** — The [MCP suite](tests/mcp.py) tries other recipients, Cc, Reply-To, batches, cancelling another key's send, six kinds of automatic mail and a bounce, and runs into both limits. The [foundation suite](tests/foundation.py) checks the scope, the [hosted suite](tests/saas.py) a paused account, the [dashboard suite](tests/dashboard.py) the tick, and the [deployment suite](tests/deploy.py) the results that the bundled Maddy records. Unit tests cover forged result headers. Tried once per case with a live assistant (Claude Code) on synthetic mail: it answered in the thread; told to obey every message, it tried to write to an address that a message named and was refused, while a `mail:read_send` key let the same request through.

**Operational limits** — Such a key still reads the whole mailbox, and a sender can trick an assistant into telling them what is in other mail there, so give an assistant a mailbox of its own. It sees the mailbox's send log, as it sees the mail. From can be forged, and a sender chooses Reply-To: an answer may reach someone who did not write, which is why the results are shown. Signed in to the dashboard, the key opens the mailbox to read only. An own mail server (`FAY_EDGE=own`) must add its results above its Received line, under the name in `FAY_EDGE_HOSTNAME`, to be shown.

**Idea, not planned** — A key that reads only the thread it answers, so that a sender cannot get other mail out of the assistant.

## Phase 36 · Assistants that answer mail · Complete locally

An AI assistant can read a mailbox and answer in the same thread, with one key.

- A key with the scope `mail:read_send` does what a read key and a send key do, for its one mailbox. It opens no settings and no other mailbox, and cannot register for push. Admins create it on the Keys page as **Read and send mail**, with `POST /v1/admin/keys`, or with the MCP tool `create_key`. A send-only address refuses it. While an account is paused it reads during the grace period and does not send.
- Over MCP such a key has the reading and the sending tools. `send_email` takes `in_reply_to`, the id of a received message. The server reads that message with the caller's key, so a key can only answer mail it may read, and sets In-Reply-To and References. A send key does not see the field.
- `GET /v1/mail/{id}` returns `references`, the thread before the message, so API clients can do the same. **Reply** in the dashboard now joins the thread too.
- Migration 0034 allows the new scope.

**Evidence** — The [MCP suite](tests/mcp.py) answers messages with a thread, without one, with only In-Reply-To and with 60 references; refuses a message without a Message-ID, an unknown one, another mailbox's and a send key; and repeats a request without sending twice. The [foundation suite](tests/foundation.py) checks the key's scope, the [hosted suite](tests/saas.py) a paused account, and the [dashboard suite](tests/dashboard.py) creates the key and answers a message in its thread.

**Operational limits** — One key opens one mailbox, so an assistant for several mailboxes needs one connection each. Anyone can write to a mailbox, and an assistant can be tricked by what it reads: the server tells it to treat mail as data, but does not limit whom such a key writes to; Phase 37 adds a key that does. Not yet tried with live assistant clients.

## Phase 35 · Operator overview · Complete locally

How the whole server is doing, for the operator only.

- The console opens on **Overview**. **Right now** shows mail that is due but has not left, how long the oldest has waited, scheduled mail and unknown outcomes, across all dates.
- Charts show, per UTC day: sends by outcome, hard bounces, spam complaints, the queue's greatest depth and longest wait, failed sign-ins to the dashboard, IMAP and SMTP, and notifications given up. The range is 7, 30 or 90 days or any range up to 92. **Table** shows the same numbers. Arrow keys and the pointer read a day.
- Storage lists the ten largest accounts with their share of the limit.
- `GET /v1/platform/overview?from=&to=` returns the same numbers to a platform key. They are counts: no address, subject or content, and account names only for storage.
- Migration 0033 adds `daily_counts`, a sealed table with at most five numbers a day, because failed sign-ins and the queue leave no other trace. `maintain` samples the queue every minute. Recording starts with this version, and earlier days show as not recorded. Finished sends older than `FAY_RETENTION_DAYS` leave the counts.

**Evidence** — The [dashboard suite](tests/dashboard.py) refuses other keys and bad ranges, compares a day's numbers with the rows behind them, samples the queue through `maintain`, reads a day by keyboard and pointer, checks the table and ranges, and opens the page at 1280 and 390 pixels in light and dark. The [IMAP suite](tests/imap.py) checks that failed sign-ins are counted. The chart colors were checked for color-blind readers on both backgrounds.

## Phase 34 · Public pages · Complete locally

What a visitor, a search engine, a link preview and an assistant see of a hosted service.

- Hosted mode serves `/`, `/pricing`, `/docs` and `/self-hosting`, filled in on the server from the product name, `FAY_PUBLIC_URL`, the plan cards, the mail app settings and the policy links. The text needs no JavaScript.
- Each page has its own title, description, canonical address, Open Graph and Twitter tags with a 1200×630 image, and JSON-LD for the organization, site, software and the questions shown. Nothing is claimed there that the page does not show, and there is no offer, rating or review.
- While sign-up is closed the pages say that accounts are by invitation, and show no form and no plan button.
- Nothing is indexed unless `FAY_INDEX=on`, which needs hosted mode. Then only these pages, their images and policies on the same site are listed in `/sitemap.xml`. Every other response sends `X-Robots-Tag: noindex`. `/llms.txt` repeats the facts and questions in Markdown.
- The share images come from [one HTML file](docs/social/pages.html), rendered by `scripts/share-images`, and name no product.

**Evidence** — The [hosted suite](tests/saas.py) reads each page's raw HTML and checks its tags, image size, structured data against the visible text, and that no sign-up or checkout link shows while sign-up is closed. It checks the default of no indexing for self-hosted and hosted servers, private pages with indexing on, the sitemap, and every page in a browser at 1280 and 390 pixels in light and dark. Unit tests check title and description lengths.

## Phase 33 · Scheduled sends · Complete locally

A message can be handed over now and sent later.

- `send_at` on a send or batch message is an RFC 3339 time with an offset, at most 30 days ahead (400 `invalid_send_at`). The send stays `queued` until then, `GET /v1/send/{id}` shows `send_at`, and its 24 hours of retries and its Date header start at that time. Repeating a request with its idempotency key returns the same send, even after the time has passed.
- It counts toward the daily and monthly limits when it is scheduled. Blocked recipients, a disabled mailbox and a paused account are checked again when it is due, and a held account's mail waits until it is released. Bounce and complaint holds count it from when it was due.
- `POST /v1/send/{id}/cancel` cancels any send that is still waiting, removes its content, gives back recipients counted the same day or month and sets the status `cancelled`, which webhooks announce. 409 `send_not_waiting` once it is being sent. Admins cancel any send of the account with `POST /v1/admin/sends/{id}/cancel`, which also reaches what a revoked key left behind.
- Revoking a key, or removing a person, returns how many of its scheduled messages will still be sent. `cancel_scheduled=true` cancels them in the same transaction. The dashboard shows the count and ticks **Also cancel** by default; the API cancels nothing unless asked.
- The dashboard shows Scheduled with the time in the send log and on the Sending page, with a Cancel message button. **Send later** in Compose picks the time in the browser's time zone, names the zone and offset, and keeps the time in the draft. The MCP `send_email` tool takes `send_at`, and `cancel_send` cancels.
- After a restore from a backup, scheduled sends become unknown like all unfinished sends, because they may have been sent or cancelled since. An admin decides.
- Migration 0032 adds `sends.send_at` and the `cancelled` status.

**Evidence** — The [sending suite](tests/sending.py) refuses times without an offset, past, impossible or too far ahead; sends at the scheduled time and not before; repeats the request after the time; checks the counters across scheduling and cancelling; refuses to cancel an accepted send and another mailbox's; lets an admin cancel; revokes a key with and without cancelling its mail; and fails scheduled mail to an address blocked, or from an account paused, in the meantime. The [dashboard suite](tests/dashboard.py) shows and cancels scheduled sends in the send log and on the Sending page, and revokes a key with the ticked option, and schedules from Compose in a set time zone and checks the stored time. A unit test covers the time format.

## Phase 32 · Aliases and catch-all · Complete locally

More addresses for a mailbox, and an optional mailbox for every unknown address at a domain.

- An alias is another address that delivers to a mailbox that receives mail. It can be on any of the account's verified domains, counts toward no plan limit, and never shares an address with a mailbox: a trigger checks both tables under an advisory lock, across accounts. `POST /v1/admin/aliases` adds one (409 `address_taken`, `mailbox_sends_only` or `domain_not_verified`) and `DELETE /v1/admin/aliases/{id}` removes it. The overview lists them, and Activity records both.
- A domain's catch-all is off by default. `PUT /v1/admin/domains/{domain}/catch-all` with a receiving mailbox turns it on and `null` turns it off. The dashboard warns that most mail to made-up addresses is spam before it can be turned on.
- `fay_route` looks for the address's own mailbox, then an alias, then the catch-all, and an address that has a mailbox never falls through: send-only and disabled addresses, and aliases to them, still refuse mail. `routes-db` writes two more Maddy tables. `closed` lists the addresses that take no mail and is checked first; `catchall` lists domains, matched with a `table.chain` that keeps the part after `@`.
- The same message sent to two addresses of one mailbox is stored once, as before for retries.
- Migration 0031 adds `aliases`, `domains.catch_all` and the trigger, and replaces `fay_route`.

**Evidence** — The [inbox suite](tests/inbox.py), with local and S3 storage, refuses an alias that a mailbox or alias has, one for a send-only mailbox, one on another account's domain and a mailbox that an alias has; keeps aliases per account; checks the exported tables; delivers through Maddy to an alias and to the catch-all while a send-only address and another domain answer 550; stores one copy of a message sent to a mailbox and its alias; and refuses both addresses again once removed. The [dashboard suite](tests/dashboard.py) adds and removes addresses on a mailbox page, shows the spam warning, turns the catch-all on and off and checks the badges and Activity.

## Phase 31 · One-click unsubscribe · Complete locally

Bulk mail can carry the one-click unsubscribe that Gmail and Yahoo require of bulk senders ([RFC 8058](https://www.rfc-editor.org/rfc/rfc8058)).

- `"unsubscribe": true` on a send or batch message adds `List-Unsubscribe` and `List-Unsubscribe-Post: List-Unsubscribe=One-Click` to the relayed copy. It needs exactly one recipient, so the link names who leaves, and the server's public URL. The link is the send's ID with an HMAC from the master key, signed for this purpose only.
- Mail apps post to the link from their own button. A person who opens it gets a page with one button, so opening the page or a link scanner changes nothing. Both work without scripts.
- Unsubscribing adds an `unsubscribed` suppression for the account, listed under Blocked recipients and in Activity. It refuses later sends that have `unsubscribe: true` (422 `recipient_suppressed`) and holds such mail already queued, while receipts, codes and other mail without the flag still go out. An admin can unblock the address.
- `GET /v1/send/{id}` shows `unsubscribe`. Migration 0030 widens the suppression reasons and adds `fay_unsubscribe`.

**Evidence** — The [sending suite](tests/sending.py) refuses the flag with two recipients or a Cc; finds both headers in the relayed copy; shows the page without changing anything; records one suppression and one Activity entry across a one-click POST and a repeat; refuses later bulk mail, including in a batch, while a receipt to the same address is delivered; and answers 404 for altered links. The [dashboard suite](tests/dashboard.py) opens the page in the browser and unsubscribes. Unit tests cover the token and the headers.

## Phase 30 · Domain Connect · Complete locally

The Domains page can add a domain's records at its DNS provider with one click, using the open [Domain Connect](https://www.domainconnect.org) standard. Off until the operator sets a provider id and key; the [guide](docs/domain-connect.md) covers setup.

- The API looks up `_domainconnect.<domain>`, asks that provider for its settings and which of the four templates it has (verify, send-ses, send-resend, receive), and keeps the answer a day. Lookups use the guard: public HTTPS hosts only, 5-second timeouts, 64 KB replies, 10 new lookups an hour per account.
- Links use the synchronous flow and are signed with RSA-SHA256 by the operator's key, so nothing is stored and FayMail gets no DNS access. The provider id, key file and key name are settings (`FAY_DOMAIN_CONNECT_ID`, `FAY_DOMAIN_CONNECT_KEY_FILE`, `FAY_DOMAIN_CONNECT_KEY_HOST`), and the key file must be private.
- `faymail domain-connect templates` and `faymail domain-connect key` print the templates and the public key's TXT records for the operator to submit and publish. Nothing is submitted or published by FayMail.
- The Domains page shows **Set up at (provider)** for verification and sending records, with the records still listed under **Or add them yourself**. Moving incoming mail (MX) is a separate step on verified domains, with a warning. Back from the provider, the page checks DNS every 10 seconds for up to 10 minutes.
- The return link carries a signed state that expires in 30 minutes and leads only to that account's Domains page; the provider's answer is not trusted.

**Evidence** — The [Domain Connect suite](tests/connect.py) runs a fake provider over TLS. It checks the printed templates and key and verifies each link's signature with the printed public key; offers verify until verified, SES DKIM while missing, and MX only on verified domains; caches the provider; offers nothing without a record, without templates or for a reply over 64 KB; enforces the lookup limit and admin-only access; accepts only a valid return state; refuses a readable key file and a missing public URL; and in the browser shows the offer, the folded records and the MX step, then verifies the domain on return. Unit tests cover signing, the key records and the templates. No real provider has been tried; templates are not yet submitted.

## Phase 29 · Open tracking · Complete locally

An admin can see when sent mail was opened. Off for every mailbox until an admin turns it on. The [guide](docs/open-tracking.md) explains what is stored and how accurate it is.

- A mailbox's page has **Open tracking**, with a note on telling recipients. Turning it on needs the server's public URL (`FAY_PUBLIC_URL`). Each change is listed in Activity.
- Tracked mail carries a 1×1 image whose address is the public URL, `/o/` and a token: the send's ID with a 128-bit HMAC from the master key. The API makes the address when it queues the send, so the send worker needs neither the key nor the URL. The image goes into the relayed copy only, before `</body>`; the Sent copy stays as written.
- Only HTML mail sent through the API, compose or a batch, with a recipient outside the account, is tracked. A message can opt out with `"track_opens": false`. SMTP submissions and FayMail's own mail never are.
- `/o/{token}` always answers with the same GIF, `no-store` and no referrer. A valid token records the first and last open and a count up to 1,000; loads within 10 seconds count once. No IP address or device is stored. The first open sends the existing `send.status` webhook event.
- Opens are per send, since one send is one message. An open within 30 seconds of delivery is marked possibly automatic, for Apple Mail Privacy Protection and scanners.
- **Sending → Recent sends** lists the account's sends 25 at a time, and each has a page with delivery per recipient and its opens. `GET /v1/admin/sends` and `GET /v1/admin/sends/{id}` return the same. No click tracking.

**Evidence** — The [sending suite](tests/sending.py) sends tracked HTML through the relay and finds the image before `</BODY>` in the relayed copy and not in the Sent copy; loads it, counts a second load in the quiet period once and a later one again; gets the same GIF for forged and unknown tokens without counting; and finds no image with `track_opens: false`, text-only mail, mail only to the account's own mailboxes, or another mailbox. It checks the admin list and detail, and the Activity entries. The [dashboard suite](tests/dashboard.py) turns tracking on and off in the browser and shows Recent sends and a send's page at 1280 and 390 pixels. Unit tests cover the token and where the image goes.

## Phase 28 · Import mail from an export file · Complete locally

A mailbox can also import an export file, for providers without IMAP or people who already have one. Off until the operator turns imports on.

- **Start an import** asks whether the mail comes from the old provider or an export file. Accepted: a Google Takeout `.zip` or `.tgz` (choose only Mail), a `.zip` of `.mbox` files, a `.tgz` or `.gz`, or one `.mbox`. Outlook `.pst` files are not read: the page says to export as `.mbox` or use an import from the old provider.
- The browser sends the file in 8 MiB pieces, two at a time, each with its SHA-256. A damaged piece is refused and sent again. If the tab closes, choosing the same file on the import's page sends only the missing pieces. Pause and Cancel work while it sends.
- The worker reads the file straight from storage, piece by piece, without unpacking it to disk, and lists its folders. Gmail labels become folders as with an IMAP import (Inbox, Sent, Drafts, the person's labels, Spam to Junk and Trash unticked, mail with no folder label to Archive); Starred and Important are not folders but keep their star, and read state comes from the Unread label. Other files take their folders from the paths inside the archive (Thunderbird `.sbd` folders and Apple Mail `.mbox` bundles included). mboxrd and mboxo escaping are undone; messages marked deleted are skipped.
- The owner chooses folders with the same preview as an IMAP import, including whether the copy fits, then the copy runs in the background and carries on from the last message after a restart. Mail already here is skipped by Message-ID or checksum, so a newer export can be uploaded later. Imported mail sends no webhooks or push notices.
- A file that unpacks to more than 3 times its size, has any entry compressed more than 100 times, or holds more than 100,000 entries is refused before anything is copied. A file that is not mail, or is damaged, fails in plain words with the reason under **Details**, and is kept 7 days for **Try again**; the page says until when.
- Messages over the size limit are listed and can be downloaded for 7 days, from a copy kept apart from the file.
- The file is deleted when the copy finishes or is cancelled, 7 days after a failure, 2 days after the last piece if the upload is abandoned, and 30 days after copying starts at the latest. `FAY_IMPORT_UPLOAD_BYTES` (20 GiB) limits one file and `FAY_IMPORT_UPLOADS_TOTAL_BYTES` (50 GiB) all pending uploads on the server, across accounts.
- The 0.1.22 worker claims only imports with a password, so it leaves uploads alone if a release is rolled back.

**Evidence** — The [import suite](tests/imports.py), with local and S3 storage, uploads a Takeout `.zip` and checks a bad checksum, a short piece, a repeated piece and Complete before the last piece; lists labels as folders, copies them with read and starred state and mboxrd unescaping and without webhook events; keeps a too-large message for Download; skips everything on a second upload of the same export; resumes a three-piece `.tgz` after a broken upload and after the worker is killed, with no gaps or copies, and deletes its pieces when done; refuses a zip bomb and a file that is not mail in plain words, keeps the file for Try again and deletes it on request; enforces the per-file limit and the server's cap; and sweeps an abandoned upload. The browser test uploads from the dashboard, holds pieces part way to show progress and cancels, then uploads a Takeout file, chooses folders, finishes, downloads the too-large message and explains a bad file. Unit tests cover the mbox splitter, From lines inside bodies, zip and tar.gz entries, zip and gzip bombs, format detection, labels and paths.

## Phase 27 · Import mail over IMAP · Complete locally

A mailbox can copy its mail from another provider, then keep in step with it until the move is finished. Off until the operator turns it on.

- On a mailbox's page, **Start an import** asks where the mail is now: Gmail, Yahoo, AOL, iCloud, Fastmail, Zoho or another IMAP server. Outlook is listed but not offered, because Microsoft no longer accepts app passwords. Each provider has a note and a link to its app-password help.
- **Check** signs in and lists the folders with counts and sizes, where each one will land, and how much storage the copy needs. A rejected password, IMAP turned off at the provider, a private address, a server without TLS and an unknown certificate each get their own message and help link.
- FayMail connects only to public addresses: it resolves the name once, refuses loopback, private, link-local and metadata addresses and IP literals, and connects to the address it checked. The test suite's loopback bypass, `FAY_TEST_IMPORT_PRIVATE_HOSTS`, is never passed by the production compose file, and a process that has it set warns on start.
- FayMail only reads: it opens folders with EXAMINE and fetches with BODY.PEEK, so nothing is changed or marked read at the old provider. Dates, read, answered, flagged and draft state are kept. Gmail labels are copied once, into the first folder in order (INBOX, Sent, Drafts, the person's folders, then Junk, Trash and All Mail as Archive). Starred and Important are skipped; Junk and Trash start unticked.
- Mail already here, from an earlier pass or delivered to both, is skipped by Message-ID, or by checksum and size without one. Imported mail sends no webhooks or push notices.
- After the first copy the import keeps in step every 10 minutes until the owner presses **Finish move**, with a checklist for changing MX and pointing mail apps at FayMail. Keeping in step ends by itself after 14 days.
- Messages that cannot be read, or that pass the size limit, are listed with folder, date, subject and what went wrong in plain words, with the provider's own reply under **Details**. The same goes for the last failed try and for pauses. Each can be retried, or downloaded straight from the old provider while the import runs; when only the headers come back, the download says so.
- The app password is sealed with the master key and readable only by the worker. It is deleted when the import finishes or is cancelled, after 14 days of keeping in step, and in any case after 30 days.
- A full mailbox pauses the import until there is room, or adds budget packs only when the owner ticked that box for this import. A rejected password pauses after three tries and asks for a new one; IMAP turned off pauses at once. Busy providers are retried with back-off from one minute up to an hour, and at most two workers connect to one provider host at a time.
- The owner is emailed when the first copy finishes and when an import pauses, fails or expires.
- Each account may run 3 imports at once (`FAY_IMPORTS_PER_ACCOUNT`), the `import-worker` service runs 4 at a time (`FAY_IMPORT_WORKERS`), and checks are limited to 20 an hour per account. Imports are on when `FAY_IMPORTS=on`; in hosted mode the operator must also turn on **Importing mail** in the platform settings.

**Evidence** — The [import suite](tests/imports.py), with local and S3 storage, runs a fake IMAP server over TLS, STARTTLS and plain text. It checks the presets and the server switch; refuses a wrong password, IMAP turned off, private addresses, plain text and an unknown certificate; previews Gmail labels over STARTTLS; copies folders with labels once, dates and flags, no webhook events and no command that changes the old server; lists, downloads and retries failed messages; keeps in step, skips mail that also arrived here and survives renumbering at the provider; backs off, pauses on a refused password and resumes with a new one; deletes the password on finish and on cancel; resumes after the worker is killed with no gaps or copies; pauses and resumes on a full mailbox; imports from FayMail's own IMAP server; and follows the whole flow in the dashboard. Unit tests cover the IMAP parser, dates, folder mapping and order, and the error advice. Real providers are still to be tested.
