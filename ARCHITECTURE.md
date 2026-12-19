# FayMail architecture and delivery plan

**Phases 1–4 complete locally · Phase 5 next**

[Phase history and test evidence](PHASES.md) · [Setup and API examples](SETUP.md) · [Agent guide](agent.md)

FayMail is a self-hosted, multi-tenant mail API. Maddy handles SMTP. Clients retrieve mail over HTTP using mailbox-scoped keys. There are no IMAP, JMAP or POP endpoints.

## 1. System boundary

### Current implementation

```text
Local SMTP client → Maddy inbound socket → persistent queue → private LMTP socket
                                                                    ↓
                                                          faymail receive
                                                           ↙           ↘
                                           PostgreSQL                    Raw MIME
                                    metadata, quotas, events       local disk or S3
                                                           ↖           ↗
Client → loopback HTTP → faymail api → scoped mailbox queries and downloads
                              ↓
                    PostgreSQL send jobs → faymail send-worker → tenant socket → outbound Maddy → Resend or SES
                              ↑                                                                       ↓
                              └──────────────── signed delivery callbacks ────────────────────────────┘
```

The supplied [Maddy configuration](config/maddy.conf) runs stock [Maddy](https://github.com/foxcpp/maddy) 0.9.8 with container networking disabled. The Rust binary runs separate API, receiver and send worker processes. All use the same PostgreSQL database and storage settings. The API binds to loopback on port 8080 by default. The separate `serve` command runs the original capture lab and mock relays. It shares the inbox socket with `receive`, so run only one at a time.

### Planned production paths

- Publish inbound SMTP on port 25 and serve the API over HTTPS. Keep LMTP and relay submission private.
- Verify Phase 4 sending and callbacks with controlled Resend and SES accounts. Expose the callback routes over HTTPS.
- Phase 5 consumes committed mail events for Web Push and signed webhooks. The dashboard will use vanilla JavaScript and compiled Tailwind CSS.
- Phase 6 covers release packaging, operations and production safeguards.

### What changes from the reference architecture

| Reference design | FayMail decision | Reason |
|---|---|---|
| Static list of two recipients | Generate a Maddy recipient table from active mailboxes | Provision tenants without hand-editing the server configuration |
| CRM sends directly to SES | FayMail submits through a private Maddy listener to the tenant’s configured smart host | Keep provider credentials and SMTP routing in Maddy |
| CRM threads, classifies and assigns messages | Store individual messages and expose an ordered sync stream | Clients can implement their own inbox workflows |
| Raw files on a local disk | Local disk by default, optional S3-compatible storage | Keep raw MIME outside PostgreSQL and let operators choose the storage backend |
| Internal service token plus network allowlist | Separate scoped keys for sending and reading, with tenant checks on every operation | External clients need independent revocation and isolation |

## 2. Tenants, mailboxes and credentials

An operator runs `tenant-create` to set a tenant name and byte limit and issue its first admin key. A tenant can claim several domains. Only a successful DNS TXT challenge grants exclusive ownership. Pending claims do not reserve a domain. Each mailbox has a unique lowercase ASCII address. No catch-all or automatic plus-address rewriting is configured.

| Credential | Available now | Planned |
|---|---|---|
| Operator database login | Migrations, tenant bootstrap, admin key recovery, route export, relay rendering and cleanup | Deployment automation |
| Tenant admin key | Domains, mailbox settings, quotas, held mail recovery, relay and callback settings, send limits, suppressions, unknown sends, scoped keys and audit history | Dashboard sessions and notification settings |
| Mailbox read key | Sync, message detail, raw mail and attachments | Client subscriptions with the optional `push:register` grant |
| Mailbox send key | Send from the bound mailbox and inspect its submissions | CC, Reply-To and attachments |

The API accepts bearer keys. It returns the secret once and retains a digest, prefix, scope, expiry, last use and revocation state. Requests use a restricted database role and transaction-local tenant context under PostgreSQL row-level security. Mail reads check the mailbox binding too. Tenants configure their own relay credentials. FayMail encrypts them using a separate master key and returns only configuration metadata. Live provider verification remains pending.

## 3. Receiving and durable storage

1. The operator runs `routes-db` after provisioning changes. This exports active verified addresses into Maddy [file tables](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/table/file.md). Each file is replaced atomically and reloaded independently. The inbound listener rejects unknown envelope recipients with 550 and limits mail to 14 MiB.
2. Maddy persists accepted messages in its [queue](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/targets/queue.md). It delivers by [LMTP](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/targets/smtp.md) to the receiver. Each envelope recipient gets a separate result, including Bcc recipients. Header addresses never authorize delivery.
3. The receiver resolves the verified address using `fay_route`, enters the tenant transaction and checks for retries. It parses MIME with bounded nesting and part counts. Damaged messages retain their original bytes and can carry a parse warning.
4. A committed `uploading` row records the object UUID, backend, metadata, size and SHA-256 checksum. The receiver writes the raw message outside the transaction under `mail/{tenant}/{mailbox}/{object}.eml`. The backend is installation-wide. Changing directories or buckets does not migrate existing mail.
5. The receiver locks the tenant, rechecks duplicates and calls `fay_promote`. A successful promotion locks the mailbox, charges both counters, allocates the next mailbox ID, marks the message `ready` and inserts one `mail_events` row in the same transaction. Only ready messages can sync. Held messages follow the recovery procedure in section 7.
6. The receiver acknowledges committed or previously stored deliveries. Missing mappings and storage failures return temporary errors. The operator command `cleanup` removes discarded objects and uploads abandoned for more than 24 hours. It leaves ready and held mail intact.

**Retry boundary.** The lab preserved identical raw bytes across queued retries. Phase 3 matches the raw SHA-256 digest, envelope sender and mailbox for 48 hours. This can collapse genuinely identical submissions in that window. A sender-controlled Message-ID alone cannot identify a delivery. Alert on old queue entries and exhaustion before mail expires.

## 4. Client API

Version routes under `/v1`. IDs are opaque to callers and serialized as strings to avoid JavaScript integer precision loss. A client starts at `"0"`.

```http
POST /v1/mail/sync
Authorization: Bearer <inbox-key>
Content-Type: application/json

{"last_email_id":"41","limit":50}
```

```json
{
  "emails": [
    {"id":"42","from":"sender@example.net","subject":"Order update","received_at":"2026-12-18T12:00:00Z","has_attachments":true}
  ],
  "next_last_email_id":"42",
  "has_more":false
}
```

- Serialize writes with a per-mailbox counter row locked until commit. An ordinary global sequence can expose a later commit first and make a client skip mail. Index and enforce uniqueness on mailbox and cursor.
- Return IDs strictly greater than the supplied cursor in ascending order. Default to 50, cap at 100 and fetch one extra row to determine `has_more`. Keep the cursor unchanged on an empty page.
- Clients persist the cursor after saving the page, deduplicate by mailbox and ID, then repeat while more pages exist. Each device keeps its own cursor. Sync on startup, reconnect, notification and occasional polling. Never advance directly to a notification's ID.
- Start with append-only incoming mail. For future retention, return `410 cursor_expired` with resync instructions when history has been removed. Read flags, moves and deletes need a separate change stream.

### Available mail routes

| Route | Purpose |
|---|---|
| POST /v1/mail/sync | Fetch summaries after a mailbox cursor |
| GET /v1/mail/{id} | Fetch parsed content and attachment descriptors |
| GET /v1/mail/{id}/raw | Download original .eml |
| GET /v1/mail/{id}/attachments/{part} | Download an attachment scoped to its parent message |
| POST /v1/admin/mailboxes/{id}/recover | Release held messages within quota |

The [setup guide](SETUP.md) lists the administration and key routes. Invalid keys return 401, missing scopes 403 and inaccessible objects 404. Raw reads verify the stored checksum. Missing or damaged objects return 503. Message details expose text and sanitized HTML. Downloads use binary responses and server-generated filenames.

### Available sending routes

| Route | Purpose |
|---|---|
| POST /v1/send | Accept an authenticated outbound job |
| GET /v1/send/{id} | Return the submission state, safe error details and delivery per recipient |
| PUT /v1/admin/sending | Set the tenant's daily recipient limit |
| PUT /v1/admin/callbacks | Save a Resend signing secret or an SNS topic |
| POST /v1/admin/sends/{id}/resolve | Retry or close an unknown outcome |
| POST /v1/admin/suppressions | Block a recipient |
| DELETE /v1/admin/suppressions/{address} | Allow a recipient again |
| POST /v1/callbacks/{provider}/{tenant} | Receive signed Resend or SES events |

### Planned routes for Phase 5

| Route | Purpose |
|---|---|
| POST /v1/push/subscriptions | Register or refresh a device's Web Push subscription |
| DELETE /v1/push/subscriptions/{id} | Revoke that client's subscription |
| PUT /v1/admin/mailboxes/{id}/notifications | Choose off, push or webhook and configure the destination |

## 5. Notifications planned for Phase 5

Phase 3 writes one durable event per ready message. No dispatcher runs yet.

Each mailbox selects one mode. **Off** supports polling. **Push** fans out to active registered clients using Web Push with VAPID. **Webhook** sends a signed HTTPS POST to one configured endpoint. Defer native APNs and FCM integrations beyond launch.

Use a minimal event such as `{"event_id":"evt_123","type":"mail.received","mailbox_id":"mb_7","email_id":"42"}`. Keep addresses, subjects and body content out of notifications. Push is a wake-up signal. Clients always fetch mail through the authenticated API.

Persist one job per event and destination. Workers lease jobs with expiry, retry transient failures with backoff and jitter, disable expired push subscriptions and expose exhausted jobs for inspection and replay. Check destination ownership and active version before every attempt. Cancel pending jobs for revoked destinations. Webhook receivers deduplicate by event ID and return 2xx after accepting an event.

Sign the timestamp, a dot and exact request body with HMAC-SHA256 using an independent endpoint secret. Send timestamp and signature headers. Verify freshness and signature before processing. Encrypt recoverable secrets at rest. Restrict outbound connections to approved public HTTPS destinations, enforce address checks at connection time, disable redirects, and bound timeouts and response sizes. Apply these controls to subscription URLs too.

## 6. Sending through Maddy

```http
POST /v1/send
Authorization: Bearer <send-key>
Idempotency-Key: order-123-receipt
Content-Type: application/json

{"to":["buyer@example.net"],"subject":"Receipt","text":"Thanks for your order."}
```

**Submission.** The API returns `202 {"id":"…","status":"queued"}` after the job is committed. The From address is always the key's mailbox. The API checks recipients, header injection, content size, suppressions and the daily recipient limit in the transaction that creates the job. The request body is read before that transaction opens.

A mailbox and idempotency key identify one job. Repeating the same request returns it, even after relay or limit changes. A different payload under the same key returns 409.

**Relay isolation.** `faymail relays` renders one Maddy [SMTP target](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/targets/smtp.md) per tenant, with required STARTTLS and that tenant's credentials. Each target has its own Unix socket, named after the tenant and a credential version. Saving relay settings changes the version, so the worker waits for the new socket and cannot use old credentials. This replaces the earlier plan to select a relay by envelope sender. The outbound container is separate from the inbound one and publishes no ports.

| Tenant setting | Upstream |
|---|---|
| Resend | [Resend SMTP](https://resend.com/docs/send-with-smtp) on smtp.resend.com, port 587 with STARTTLS, username resend and provider API key |
| Amazon SES | [Regional SES SMTP](https://docs.aws.amazon.com/ses/latest/dg/smtp-connect.html) on port 587 with STARTTLS and region-specific SMTP credentials |

**Outcomes.** Maddy relays synchronously and has no outbound queue, so FayMail owns every retry.

| Status | Meaning |
|---|---|
| queued | Waiting for its first attempt or a retry. `error` explains the last delay |
| submitting | A worker holds a ten-minute lease |
| accepted | The provider accepted the message. This is not proof of delivery |
| failed | Explicitly rejected, blocked, or expired after 24 hours |
| unknown | The message was sent but the response was lost. It is never resent automatically |

The worker commits `data_at` just before it transmits the message. If a worker dies before that point, the job returns to the queue. After it, the job becomes unknown. Maddy reports its own network failures as 450 or 554, so the worker recognizes those messages and does not treat them as provider rejections. A matching provider event resolves an unknown job. Otherwise a tenant admin checks the provider and chooses retry, accepted or failed. SMTP cannot guarantee exactly-once delivery.

**Callbacks.** Resend webhooks require a valid HMAC signature less than five minutes old. SES events require an SNS version 2 signature, the tenant's exact topic ARN and a certificate from that region's SNS host. Events are stored once and can only match sends owned by the tenant in the URL. FayMail correlates them using its Message-ID for Resend and a message tag or original Message-ID for SES, because Maddy does not return provider IDs. Permanent bounces and complaints suppress the recipient for that tenant.

Configure provider DKIM, SPF, DMARC and return-path DNS for each domain.

## 7. Deployment and operations

- **Local database** — The dedicated Compose file starts PostgreSQL with a named volume, health check and loopback-only port.
- **External database** — set `DATABASE_URL` in `.env` and omit Compose. Supply a separate migration owner URL to operator commands. Require verified TLS for remote connections. Run the same migrations in either mode.
- Before public deployment, configure MX, STARTTLS, SPF, DKIM, DMARC, rate limits and connection limits. Publish only HTTPS and inbound SMTP. Keep LMTP, relay submission, database and worker interfaces private. Persist the Maddy queue separately. Document certificate renewal, DNS checks and port requirements.
- Track queue age, retry counts, ingestion errors, notification failures, provider rejections and per-tenant storage usage. Set alert thresholds and test database restore, queue recovery and key rotation. Back up PostgreSQL, the raw store and the encryption key. Coordinate retention across snapshots and verify restore with checksums.

### Storage quotas

Configure a tenant-wide byte cap and a separate cap per mailbox. An unset mailbox cap inherits the available tenant capacity. Enforce both limits, even when the sum of mailbox caps exceeds the tenant limit. Count raw MIME bytes once per stored mailbox copy, including encoded attachments. Do not double-count retries. Track derived data and backup overhead separately for capacity planning.

The receiver holds over-quota copies and deliveries to disabled addresses separately. The default allowance is 64 MiB per tenant, set by `FAY_RECOVERY_BYTES`. Held copies have no cursor. Exhaustion returns LMTP 452 so Maddy can retry. After raising limits or reactivating a mailbox, an admin can release up to 100 copies per request, oldest first. See [capacity and recovery](SETUP.md#capacity-and-recovery).

### Release checklist

- Publish a sanitized `.env.example`, Compose files, pinned dependency locks, OpenAPI contract, example clients, contribution guide, security reporting policy and license. Use synthetic fixtures and local mail sinks in CI. Keep real credentials, deployment details and customer data out of the repository.

## 8. Build order and release gates

| Phase and status | Deliverable | Verification target |
|---|---|---|
| 1 · Complete · Mail transport prototype | Stock Maddy, mock relay, private LMTP and generated recipients | Unknown recipient and public relay attempts fail. Known mail survives restart. Verify retry identifiers, mixed recipients and upstream error propagation |
| 2 · Complete · Tenant foundation | Both PostgreSQL modes, migrations, domain ownership, scoped keys, tenant relay settings, quota limits and storage adapters | Tenant A cannot obtain a grant for B. Revoked keys fail. Send-only keys cannot sync |
| 3 · Complete · Receive and sync | MIME storage, atomic quota accounting, attachment downloads and cursor API | Tenant and mailbox limits under concurrent commits, empty pages, Bcc, malformed MIME and lost LMTP acknowledgements pass |
| 4 · Complete locally · Send API | Durable jobs and both relay configurations | Duplicate requests, throttling, ambiguous replies and callbacks pass against a fake provider. Controlled live accounts are still to be tested |
| 5 · Next · Notifications and UI | Push, webhook, mailbox settings, key management, inbox and delivery history | Offline clients catch up. Invalid signatures, unsafe URLs, expired subscriptions and replay are covered |
| 6 · Planned · Open-source release | Deployment guide, CI, backups, abuse controls and license | Fresh installations pass both database paths. Restore drill and tenant isolation tests pass |

## 9. Decisions still open

- License selection is deferred to the owner. Do not publish a release until the license is chosen.
- Choose default quota values, the daily recipient limit (currently 1,000 per tenant), recovery capacity and retention for mail and finished sends before production. Both tenant and mailbox limits must be configurable.
