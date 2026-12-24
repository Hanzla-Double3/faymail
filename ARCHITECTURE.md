# FayMail architecture and delivery plan

**Phases 1–15 complete locally · Live checks open**

[Phase history and test evidence](PHASES.md) · [Setup and API examples](SETUP.md) · [Agent guide](agent.md)

FayMail is a self-hosted, multi-tenant mail API. Maddy handles SMTP. Clients retrieve mail over HTTP using mailbox-scoped keys. An operator can also offer IMAP, and can run FayMail as a hosted service with sign-up. There are no JMAP or POP endpoints.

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

Browser → loopback HTTP → faymail api → dashboard pages and cookie sessions
Mail client → TLS on 993 → faymail imap → the same mailbox rows and stored messages
Mail client → TLS on 465 or STARTTLS on 587 → faymail imap → the same send jobs as the API
faymail import-worker → TLS on 993 or STARTTLS on 143 → another provider's IMAP server, read only
PostgreSQL notification jobs → faymail notify-worker → webhook endpoints and browser push services
```

The supplied [Maddy configuration](config/maddy.conf) runs stock [Maddy](https://github.com/foxcpp/maddy) 0.9.8 with container networking disabled. The Rust binary runs separate API, receiver, send worker and notification worker processes. All use the same PostgreSQL database and storage settings. The API binds to loopback on port 8080 by default. The separate `serve` command runs the original capture lab and mock relays. It shares the inbox socket with `receive`, so run only one at a time.

### Production paths

The [deployment guide](docs/deployment.md) runs everything on one server. Caddy serves HTTPS, a second Maddy configuration accepts SMTP on port 25, and LMTP and relay submission stay private. These checks remain:

- Verify Phase 4 sending and callbacks with controlled Resend and SES accounts. Expose the callback routes over HTTPS.
- Verify Web Push with real browsers. Browsers offer push only on HTTPS or localhost.
- Run the deployment on a public server with a real certificate and MX record.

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
| Tenant admin key | Domains, mailbox settings, quotas, held mail recovery, relay and callback settings, send limits, suppressions, unknown sends, scoped keys, notification settings and history, and audit history | None |
| Mailbox read key | Sync, message detail, raw mail and attachments. Browser push registration with the optional `push_register` grant | None |
| Mailbox send key | Send from the bound mailbox, with Cc, Reply-To and attachments, and inspect its submissions | None |
| Mailbox read and send key | Everything the two keys above do for the bound mailbox, except push registration. Can write to anyone | None |
| Mailbox reply key | Read the bound mailbox, and answer a received message to its Reply-To or else its From address. No other recipient, automatic mail or batches, 5 answers to a message and 20 to an address in 24 hours. For an assistant that answers mail, in a mailbox of its own, since it reads all of it | None |
| Mailbox IMAP key | The IMAP password for one mailbox, when the operator offers IMAP and the admin turned it on for that mailbox. It opens no HTTP route | None |
| Platform key | The operator's console: sign-up, trial and free allowances, the product page's plan cards and footer links, and each tenant's plan, limits and suspension. It cannot read mail or tenant settings | None |

The API accepts bearer keys. It returns the secret once and retains a digest, prefix, scope, expiry, last use and revocation state. Requests use a restricted database role and transaction-local tenant context under PostgreSQL row-level security. Mail reads check the mailbox binding too. Tenants configure their own relay credentials. FayMail encrypts them using a separate master key and returns only configuration metadata. Live provider verification remains pending.

**Password sign-in.** People sign in with an email address and an argon2id-hashed password (19 MiB, two passes). Identities live in a sealed table that only SECURITY DEFINER functions reach, because sign-in happens before any tenant is known. What a person can open is a set of keys bound to their identity: an admin key per tenant and, for operators, a platform key. Those keys get a random digest whose token is never shown, so they cannot be used as bearer tokens; a successful sign-in opens an ordinary session for each, and row-level security applies exactly as for a pasted key. The keys stay out of the Keys page, and `DELETE /v1/admin/keys/{id}` refuses them. Admin keys for programs come from `POST /v1/admin/keys/admin`, which takes only a person's dashboard session and checks the password again before opening a transaction. Set-password links reuse the email-token table: a digest only, one use, an hour (seven days from `faymail invite`). Using one sets the hash, clears any lock and deletes every session of the identity. Unknown addresses are checked against a decoy hash so they take as long as known ones. `FAY_KEY_SIGNIN=off` stops pasted keys from starting sessions. Mailbox users are identities whose address is a mailbox's: their read, send and mail-app keys are bound to them, so IMAP and SMTP accept the password by checking it and then opening that mail-app key, while a browser session never opens a mail-app key. Wrong mail-app passwords count toward the same lock. Each password check needs 19 MiB, and the allocator keeps freed memory per thread, so every process runs at most two checks at a time in two reused buffers: memory stays bounded when many addresses try passwords at once. Reset links go to the recovery address when there is one. Admin-made links are shown to the admin only when the server cannot send mail and the person signs in nowhere else, so an admin cannot take over someone's other accounts. Two-step sign-in sends a six-digit code to the recovery address after a correct password; the password step records no success and opens no session until the code or a single-use backup code is entered. Codes are stored as a digest of the browser's challenge token with the code, so the table alone does not reveal them, and consumed or replaced challenges stay until cleanup so the five-per-hour limit counts them. A tenant admin can turn it off only for someone who holds no platform key and no other tenant's key; the operator can reset anyone.

**Dashboard sessions.** The browser sends a key once and gets an HttpOnly, Secure, SameSite=Strict cookie for it. The session lasts 12 hours, cannot extend itself and ends when the key is revoked or expires. PostgreSQL stores only its digest. A browser can hold several keys, so each request names one in the `X-FayMail-Key` header. Other sites cannot send that header, because the API never grants CORS access. A cookie without the header is rejected.

The pages come from the same binary. Their Content Security Policy allows only scripts from this origin and requires Trusted Types. Message HTML is sanitized by the server and can contain formatting tags only.

## 2a. Access modes and hosted mode

**IMAP.** `FAY_ACCESS=api,imap` starts the IMAP service. The API stays on in every mode, because the dashboard, sending and administration use it. IMAP is off for each mailbox until an admin turns it on, and it needs its own `mail:imap` key. A read key never works as an IMAP password and an IMAP key never works over HTTP. Turning IMAP off for a mailbox ends its open connections within a minute.

The IMAP server is part of FayMail rather than Maddy, so it reads the same rows under the same row-level security and the same storage. UIDs are the API's message IDs, so they only increase. The INBOX is mail with no folder. Other folders are rows in `folders`, each with its own UIDVALIDITY and last UID, while every UID still comes from the mailbox's one counter, so a message keeps a unique ID in the API wherever it is filed. COPY, MOVE and APPEND store the message again through the same path as delivery (`inbox::file`), so quotas and packs apply; `fay_promote` creates webhook events and adds storage packs only for the INBOX. A move stores the message again and, in the transaction that makes the copy ready, marks the original as removed and returns its bytes, so it needs no free space; sessions on the old folder get the EXPUNGE through the usual change number. The API's move, read state and Trash routes use the same functions as IMAP (`mailbox.rs`). `maintain` deletes mail that has been in Trash longer than `FAY_TRASH_DAYS`. The API's sync and webhooks cover only the INBOX. When `mailboxes.keep_sent` is on, the send worker stores an accepted API send in Sent after recording the outcome, setting `sends.filed_at` first so a copy is made at most once; this is why the send worker has storage settings. Flags are stored per message and shared by every session of that mailbox. A database notification wakes IDLE sessions. EXPUNGE locks the tenant, marks the message as being removed and returns its bytes to both quotas in one transaction, then deletes the stored object. A redelivery of the same message within 48 hours is still recognized as a retry. Ten failed logins from one address in 15 minutes block that address for the rest of the window. Outside loopback the server only accepts TLS.

**Sending from mail apps.** The same service accepts SMTP submission on 465 and 587. AUTH is offered only after TLS, except on loopback. A mail-app password sends only if it was made with `can_send`. The From header must be the mailbox address. Every To and Cc address must be in the envelope, and the rest of the envelope becomes Bcc, which never appears in the sent headers. The message is parsed into the same content the API stores and goes through the same `enqueue`, so daily limits, suppressions and delivery tracking apply. The app's Message-ID is the idempotency key. A trigger queues a notice in the same transaction that records a failure or bounce of such a send, and the service then stores a "Not delivered" message in the sender's inbox.

**Hosted mode.** `FAY_MODE=saas` serves a product page at `/` and the dashboard at `/app`. A visitor asks for a sign-up link by email. The link creates a tenant on a 14-day trial and its owner chooses a password, then signs in with it like everyone else. Links last an hour and work once. Each address gets three links an hour and each client address ten requests. The answer never shows whether an address has an account. System emails go through an ordinary FayMail send key named by `FAY_SYSTEM_SEND_KEY`.

**Who sets the provider.** In self-hosted mode a tenant admin saves the sending provider and its delivery callbacks, and the operator activates them with `./deploy relay`. In hosted mode the operator owns them: `PUT /v1/admin/relay` and `PUT /v1/admin/callbacks` return `403 managed_by_operator`, and the console sets them through `/v1/platform/tenants/{id}/relay` and `/callbacks`, which open a transaction as that tenant and write the same rows, with audit entries that have no key as actor. A tenant sends through platform sending unless the operator gives it its own provider. Tenants keep their limits, suppressions and their own webhooks. The console's server card shows the mode, storage and platform sending from the environment, never secrets. Self-hosted tenant admins get the same card on a Server page from `GET /v1/admin/server` (403 in hosted mode), with their own provider and whether it is active: the API checks that the relay socket named after the current credential version exists, so saved settings read as waiting until `./relay apply` runs.

**Plans.** A tenant is self-managed, on a trial, on the free allowance or on a custom plan. Plan tenants cannot change their own storage or sending limits, and their mailbox and domain counts are capped. Sending can also have a limit per UTC calendar month, kept beside the daily count in the same row update. `maintain` ends expired trials.

**Paused accounts.** When a trial ends and the operator offers no free allowance, `maintain` pauses the tenant instead of suspending it. A pause sets `paused_at` and `paused_until`, the end of a grace period the operator chooses. A paused tenant can still sign in, view its pages and, until `paused_until`, read mail over the API and IMAP. Sending and every change return `402 account_paused`; `enqueue` checks the pause under the tenant lock, so mail apps are covered too. After the grace period, reading stops and the receiver answers new mail with a temporary 451, so the edge queue retries and finally bounces. Nothing is deleted. A new plan, a later trial end or `paused: false` from the platform ends the pause; billing does this after payment. Nothing is deleted unless the operator sets `delete_paused_days`. Then the API warns the owner 30, 7 and 1 day before, the first warning fixing `delete_after`. `maintain` marks the tenant `deleting_at`, suspends it and turns its mailboxes off, deletes its stored objects outside any transaction, and removes its rows in one transaction, leaving a `deleted_tenants` record that the API uses for the final email before clearing the address. Ending the pause clears the warnings. The API emails the owner a week and a day before such a trial ends and when it pauses, through the system send key, with a definer function that lists who is due. **Sending holds.** Off until the operator sets a bounce or complaint percentage. Every few minutes the API calls `fay_hold_senders()`, which looks only at tenants with a bounce or complaint since `fay_hold_since`: 7 days ago, or the last release if later. It counts recipients of accepted or unknown sends created in that window, distinct permanent bounces and distinct complaints other than `not-spam`, and sets `send_held_at` and `send_hold` when a limit is passed. For bounces there are two stages: `send_hold` with `urgent_allowed` holds only normal mail, and at twice the limit with at least 20 bounces the hold covers everything. `enqueue` checks the hold under the tenant lock and returns `403 sending_held`, and the claim functions skip held tenants, so queued mail waits rather than fails. The API then emails the owner and, for automatic holds, the operator's alert address through the system send key, with idempotency keys built from the hold time. Releasing sets `send_released_at`. During a ramp, `fay_daily_limit` returns the lower daily limit that `enqueue` and the overview use. **Budget packs.** Off until the operator sets `packs_enabled`, and only for tenants on the custom plan whose owner chose `budget_cap`. When a send would pass `monthly_recipients`, `enqueue` calls `fay_add_packs` under the tenant lock as its last check, so a pack is only added for a send that is otherwise accepted, and the pack commits with the send. `fay_promote` does the same for storage after the mailbox's own cap allows the message: `quota_bytes` plus this month's `pack_bytes` is the tenant's limit. Each pack is a row in `budget_packs` with the operator's price label. The first pack call of a month, or `fay_pack_rollover` from the API's notice loop, starts the month: recipient packs reset, storage packs still needed renew within the cap, and if that falls short `storage_lapsed_month` is set, the tenant is over quota again and new mail is held as for any full account. Turning packs on or changing the cap takes a person's dashboard session (the owner, unless the operator allows any admin) and stores the exact consent sentence, who and when. The same loop emails owners a daily summary of new packs, the cap reached and storage lapsed, with idempotency keys from the pack time or month. FayMail does not charge; the operator's billing reads `GET /v1/platform/packs`. The operator's settings and tenant table live in tables the runtime role cannot read. The API reaches them only through `SECURITY DEFINER` functions that check the platform key or session.

## 3. Receiving and durable storage

1. The operator runs `routes-db` after provisioning changes, and `maintain` runs it every minute. This exports verified addresses into Maddy [file tables](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/table/file.md): `recipients` for mailboxes and aliases that take mail, `closed` for send-only and disabled addresses and aliases to them, and `catchall` for domains whose catch-all is on, matched through a `table.chain` that keeps the part after `@`. Maddy checks `closed` first, so a catch-all never opens a closed address. Each file is replaced atomically and reloaded independently. The inbound listener rejects unknown envelope recipients with 550 and limits mail to 14 MiB.
2. Maddy persists accepted messages in its [queue](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/targets/queue.md). It delivers by [LMTP](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/targets/smtp.md) to the receiver. Each envelope recipient gets a separate result, including Bcc recipients. Header addresses never authorize delivery.
3. The receiver resolves the verified address using `fay_route`: the address's own mailbox, then an alias, then the domain's catch-all, and only when the first match receives mail. A trigger keeps mailbox and alias addresses apart across accounts. The receiver then enters the tenant transaction and checks for retries. It parses MIME with bounded nesting and part counts. Damaged messages retain their original bytes and can carry a parse warning.
4. A committed `uploading` row records the object UUID, backend, metadata, size and SHA-256 checksum. The receiver writes the raw message outside the transaction under `mail/{tenant}/{mailbox}/{object}.eml`. The backend is installation-wide. Changing directories or buckets does not migrate existing mail.
5. The receiver locks the tenant, rechecks duplicates and calls `fay_promote`. A successful promotion locks the mailbox, charges both counters, allocates the next mailbox ID, marks the message `ready` and inserts one `mail_events` row in the same transaction. Only ready messages can sync. Held messages follow the recovery procedure in section 7.
6. The receiver acknowledges committed or previously stored deliveries. Missing mappings and storage failures return temporary errors. The operator command `cleanup` removes discarded objects and uploads abandoned for more than 24 hours. It leaves ready and held mail intact.

**Imports.** The `import-worker` process claims one import at a time with `fay_claim_import`, which takes a lease, skips imports paused for a password or IMAP turned off, and allows two leases per source host. Before connecting it resolves the host once, requires every address in the answer to be public (no loopback, private, link-local, metadata or other special ranges, and no IP literals), and connects only to those addresses, so a second DNS answer cannot move it. The test suite alone may list loopback `host:port` pairs in `FAY_TEST_IMPORT_PRIVATE_HOSTS`; production compose never passes it, and a process that has it set warns on start: port 993 with TLS, 143 only with STARTTLS, with the platform's root certificates and the hostname for SNI. It opens folders with EXAMINE and fetches with `BODY.PEEK`, so the source is never changed. Each folder keeps its UIDVALIDITY and last UID, so a pass resumes where it stopped and a new UIDVALIDITY starts the folder over, with duplicates caught by `mail.message_id` or by checksum and size. Messages are stored like received mail, outside any transaction, then promoted by `fay_promote_import`, which charges storage and adds packs only when the import allows it but writes no `mail_events`. The app password is sealed with XChaCha20 under the context `import:{tenant}:{import}`; the runtime role cannot select the column and reads it only through `fay_import_secret`, which checks the tenant and an active state. It is deleted on finish, cancel, after 14 days of keeping in step, and by `maintain cleanup` after 30 days. The API emails owners from `fay_import_notices`.

**Uploaded exports.** An upload is an import of kind `upload` with a row in `import_uploads`. The API takes 8 MiB pieces, checks each SHA-256, writes it to storage as `imports/{tenant}/{import}/{n}` outside any transaction, then records it in `import_pieces`; a new upload reserves its size under the operator's cap with `fay_upload_room`, which serializes on an advisory lock. After Complete the worker claims it with `fay_claim_upload` (uploads have no password, so the older `fay_claim_import` never sees them) and reads it through a `Read + Seek` over the pieces, fetching and verifying one piece at a time on a blocking thread: zip through its central directory, gzip and tar.gz as a stream. Limits are checked while reading: 3 times the upload unpacked, 100 times per entry, 100,000 entries, and lines and messages capped in memory. The first pass only counts folders; the copy pass sends messages through a small channel to the async side, stores and promotes them like IMAP mail, and saves the entry and offset after each one, so a restart resumes there. Too-large messages are kept as `imports/{t}/{i}/failed/{id}.eml` for Download. `fay_uploads_to_delete` lists uploads that were cancelled or passed `keep_until`, and the worker and `maintain cleanup` delete their objects.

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
| GET /v1/mail?before={id} | List summaries, newest first, for an inbox view |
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
| GET /v1/send?before={id} | List the mailbox's submissions, newest first |
| GET /v1/send/{id} | Return the submission state, safe error details, delivery per recipient and opens |
| GET /v1/admin/sends?before={id} | List the account's sends, newest first |
| GET /v1/admin/sends/{id} | Return any send of the account |
| GET /o/{token} | The open-tracking image. Public, always the same GIF |
| GET, POST /u/{token} | The unsubscribe page and its one-click POST (RFC 8058). Public |
| GET, PUT /v1/admin/mailboxes/{id}/forwarding | Where a mailbox forwards to, and whether a copy stays |
| POST /v1/admin/mailboxes/{id}/forwarding/targets | Add a forwarding address |
| DELETE /v1/admin/forwarding/{id}, POST /v1/admin/forwarding/{id}/again | Remove one, or resume it or ask it again |
| GET, POST /f/{token} | The page where an outside address confirms, stops or declines, and its one-click POST. Public |
| PUT /v1/admin/sending | Set the tenant's daily recipient limit |
| PUT /v1/admin/callbacks | Save a Resend signing secret or an SNS topic |
| POST /v1/admin/sends/{id}/resolve | Retry or close an unknown outcome |
| POST /v1/admin/suppressions | Block a recipient |
| DELETE /v1/admin/suppressions/{address} | Allow a recipient again |
| POST /v1/callbacks/{provider}/{tenant} | Receive signed Resend or SES events |

### Available notification and session routes

| Route | Purpose |
|---|---|
| PUT /v1/admin/mailboxes/{id}/notifications | Choose off, push or webhook and configure the destination |
| GET /v1/admin/notifications | List jobs, newest first, with optional `status` and `before` |
| POST /v1/admin/notifications/{id}/replay | Queue an exhausted or cancelled job again |
| GET /v1/push/key | Return the public VAPID key |
| POST /v1/push/subscriptions | Register or refresh a browser's Web Push subscription |
| DELETE /v1/push/subscriptions/{id} | Remove that subscription |
| POST /v1/session | Exchange a bearer key for a cookie. IMAP keys are refused |
| GET /v1/session | List the keys this browser is signed in with |
| DELETE /v1/session | End the selected session |

### Hosted mode and platform routes

| Route | Purpose |
|---|---|
| GET /v1/info | Mode, product name, IMAP details and, in hosted mode, plans |
| GET /, /pricing, /docs, /self-hosting | Hosted mode: public pages, rendered on the server |
| GET /robots.txt, /sitemap.xml, /llms.txt | Rules for crawlers; the last two only with `FAY_INDEX=on` |
| POST /v1/signup, /v1/signup/link, /v1/signup/complete | Email a sign-up link, check it, then use it to create the account and choose a password |
| POST, DELETE /v1/platform/session | Start or end the operator's console session |
| GET, PUT /v1/platform/settings | Sign-up switch, trial and free allowances, plan cards, footer links |
| GET /v1/platform/tenants, PUT /v1/platform/tenants/{id} | List tenants and change a plan, limits, trial end or suspension |
| PUT /v1/platform/tenants/{id}/forwarding | Allow or refuse a tenant's forwarding outside its account |
| GET /v1/platform/forwarding/declined, DELETE …/{address} | Addresses that asked never to be asked again |
| GET /v1/platform/overview | Daily counts across accounts, for the operator |
| GET /v1/platform/packs | Budget packs of a month, for the operator's billing |
| GET, PUT /v1/admin/budget | An account's budget packs; a person's dashboard session turns them on with consent |

### AI assistants

`POST /mcp` serves the Model Context Protocol, stateless over streamable HTTP, with a FayMail key as the Bearer token. Its tools depend on the key's scope and call the REST routes above inside the process with that key, so they add no new permissions. `send_email` takes the id of a received message as `in_reply_to`; it passes it on as `answers` of `POST /v1/send`, which reads that message with the same key, so only mail the key may read can be answered, and copies its thread into the headers. `faymail mcp --url` bridges stdio clients to it.

## 5. Notifications

Each mailbox selects one mode. **Off** supports polling. **Push** fans out to up to 20 registered browsers using Web Push with VAPID. **Webhook** sends a signed HTTPS POST to one configured endpoint. Defer native APNs and FCM integrations beyond launch.

**Payload.** An event is `{"event_id":"…","type":"mail.received","mailbox_id":"…","email_id":"42"}`. It never contains addresses, subjects or body content. A webhook can also opt in to `{"event_id":"…","type":"send.status","mailbox_id":"…","send_id":"…"}`. It is only a wake-up signal. Clients fetch mail through the authenticated API, so a client that misses every event still catches up.

**Delivery.** A trigger on `mail_events` creates one job per destination in the transaction that makes the message ready. Triggers on `sends` and `send_events` do the same for webhooks with `send_events` on. Workers hold two-minute leases, handle at most four jobs per tenant at once and recheck the destination before every attempt. Timeouts, connection failures, 408, 429 and 5xx responses are retried with backoff for up to 24 hours. Other refusals exhaust the job. A push service's 404 or 410 deletes the subscription. Changing or removing a destination cancels its pending jobs. Receivers deduplicate by `event_id` and return 2xx after accepting an event.

**Signatures.** Each webhook has its own secret, encrypted at rest and shown once. `FayMail-Signature` is an HMAC-SHA256 over the timestamp, a dot and the exact body. The [setup guide](SETUP.md#7-notifications) shows how to verify it.

**Destinations.** Webhook and push URLs must use HTTPS on port 443 with a hostname. The resolver used for the connection accepts public addresses only, so a DNS change cannot redirect it inside the network. Redirects and proxies are off, requests stop after 15 seconds and response bodies are never read. An operator can exempt trusted hosts with `FAY_NOTIFY_PRIVATE_HOSTS`.

**Push keys.** The VAPID key is derived from the master key. Changing the master key invalidates every subscription. A subscription lasts only while the read key that registered it is valid.

## 6. Sending through Maddy

```http
POST /v1/send
Authorization: Bearer <send-key>
Idempotency-Key: order-123-receipt
Content-Type: application/json

{"to":["buyer@example.net"],"subject":"Receipt","text":"Thanks for your order."}
```

**Submission.** The API returns `202 {"id":"…","status":"queued","message_id":null}` after the job is committed. The From address is always the key's mailbox. The API checks recipients, header injection, content size, suppressions and the daily recipient limit in the transaction that creates the job. The request body is read before that transaction opens.

**Cc and Reply-To.** Cc recipients are stored after the To recipients and count towards the same limits, suppressions and delivery reports. A send key can set any Reply-To address. The From address never changes. Its display name belongs to the send key and is copied into the job, so it is not part of the idempotency check.

**Threads.** `in_reply_to` and `references` become the matching headers. FayMail accepts any printable Message-ID without spaces or angle brackets inside, because real mail often breaks the RFC 5322 grammar. `message_id` reports the header that recipients see. Resend keeps ours. SES writes its own as `<id@email.amazonses.com>` in us-east-1 and `<id@REGION.amazonses.com>` elsewhere, so FayMail builds it from the first event. AWS does not document those domains, so check them with a live account.

**Attachments.** Files arrive as base64 in the request and wait in PostgreSQL, in their own column of the job. The job and its files are therefore committed, backed up and restored together. Status queries never read the files. A trigger deletes them with the message content once the outcome is final. An unknown job keeps them, so a manual retry sends the whole message. One tenant can have 250 MiB of files waiting and four large uploads open. The worker encodes every file as base64, so its bytes arrive unchanged.

**Batches.** `POST /v1/send/batch` takes up to 100 messages without attachments. It runs the same checks for each message in one transaction, so limits count the whole batch and nothing is queued if one message fails. Message `n` gets the idempotency key `{key}/{n}`, so a repeated batch returns its jobs and a single send can look one up.

**Recipient domains.** Before a send is queued, and outside its transaction, the API and the submission service ask DNS for each new recipient domain's MX. Only NXDOMAIN and a null MX (RFC 7505) refuse the send; every failure lets it pass. A repeated idempotency key still returns its send. FayMail's own mail and forwards are not checked.

**Order and speed.** `FAY_SEND_WORKERS` tasks each send one message at a time, at most `FAY_SEND_PER_ACCOUNT` for a tenant. They claim through `fay_claim_next`, one claim at a time under an advisory lock, so the limit per tenant is exact. The tenant with the fewest sends in progress goes first. Within a tenant, `sends.urgent` goes first, then the longest due. From three places, the last is only for urgent sends, so a code never waits for a slow news mail to finish. For platform sending the worker spreads recipients over time (`FAY_PLATFORM_SEND_PER_SECOND`) before it connects; the longest possible wait must fit in the lease, which the worker checks at start. FayMail's own sign-in codes and links are urgent. `fay_claim_send` stays for earlier releases and ignores `urgent`. Large messages share a fixed memory budget: a claim says how much room is left, and a message that does not fit stays first in line in the queue while messages up to 64 KiB go on. So the worker needs no more than 128 MB, whatever its number of tasks, and no task waits for memory.

**Open tracking.** When the mailbox has `track_opens` on, the API stores an image address in `sends.open_image` as it queues an HTML send with a recipient outside the account: `FAY_PUBLIC_URL/o/{token}.gif`, where the token is the send ID and an HMAC of it from the master key. The worker adds the image only to the copy it relays. `GET /o/{token}` verifies the HMAC, ignores repeats for 10 seconds in memory, and calls `fay_send_opened`, which records the opens and sends the first one as a `send.status` event. See [open tracking](docs/open-tracking.md).

**Forwarding.** A trigger on `mail_events` queues one `forward_jobs` row for each active target in the transaction that puts a delivered message in the inbox. `mail.caught` marks delivered mail; it stays null for imports, uploads and moves, and for mail that an earlier release takes in after a rollback, so none of those are forwarded. A loop in the API process claims the jobs and applies the rules in `src/forward.rs`. For a mailbox of the same account it stores the message there like a delivery. For an outside address it queues an ordinary send, so limits, holds, retries, suppressions and callbacks apply, with `forward_target` set and no content: the send worker finds the stored message by its checksum, replaces the headers and leaves the body alone. Just before sending it checks again that the target is active and the account may forward outside. `fay_claim_send()` of earlier releases skips such sends. A trigger on `send_events` closes the jobs and pauses a target after a hard bounce or complaint. Links hold the target's ID and an HMAC of it from the master key. See [auto-forward](docs/forwarding.md).

A mailbox and idempotency key identify one job. Repeating the same request returns it, even after relay or limit changes. A different payload under the same key returns 409.

**Relay isolation.** `faymail relays` renders one Maddy [SMTP target](https://github.com/foxcpp/maddy/blob/v0.9.8/docs/reference/targets/smtp.md) per tenant, with required STARTTLS and that tenant's credentials. Each target has its own Unix socket, named after the tenant and a credential version. Saving relay settings changes the version, so the worker waits for the new socket and cannot use old credentials. This replaces the earlier plan to select a relay by envelope sender. The outbound container is separate from the inbound one and publishes no ports.

| Tenant setting | Upstream |
|---|---|
| Resend | [Resend SMTP](https://resend.com/docs/send-with-smtp) on smtp.resend.com, port 587 with STARTTLS, username resend and provider API key |
| Amazon SES | [Regional SES SMTP](https://docs.aws.amazon.com/ses/latest/dg/smtp-connect.html) on port 587 with STARTTLS and region-specific SMTP credentials |

**Outcomes.** Maddy relays synchronously and has no outbound queue, so FayMail owns every retry.

| Status | Meaning |
|---|---|
| queued | Waiting for its first attempt, a retry or its `send_at`, which is the first `next_attempt_at`. `error` explains the last delay |
| submitting | A worker holds a ten-minute lease |
| accepted | The provider accepted the message. This is not proof of delivery |
| failed | Explicitly rejected, blocked, or expired after 24 hours |
| unknown | The message was sent but the response was lost. It is never resent automatically |
| cancelled | Withdrawn while queued. Cancelling locks the tenant and then the send, so it cannot race a worker's claim |

The worker commits `data_at` just before it transmits the message. If a worker dies before that point, the job returns to the queue. After it, the job becomes unknown. Maddy reports its own network failures as 450 or 554, so the worker recognizes those messages and does not treat them as provider rejections. A matching provider event resolves an unknown job. Otherwise a tenant admin checks the provider and chooses retry, accepted or failed. SMTP cannot guarantee exactly-once delivery.

**Callbacks.** Resend webhooks require a valid HMAC signature less than five minutes old. SES events require an SNS version 2 signature, the tenant's exact topic ARN and a certificate from that region's SNS host. Events are stored once and can only match sends owned by the tenant in the URL. FayMail correlates them using its Message-ID for Resend and a message tag or original Message-ID for SES, because Maddy does not return provider IDs. Permanent bounces and complaints about one of the tenant's own sends suppress the recipient for that tenant. The reason is stored per recipient, shortened to 500 characters without control characters.

Configure provider DKIM, SPF, DMARC and return-path DNS for each domain.

**Platform sending.** An operator can let tenants without relay settings send through the operator's own SES account. `faymail relays` then adds one more SMTP target with the platform's SES login. Its socket is named after a version derived from the region and login, kept in the sealed `platform_relay` row, so the worker waits for a new socket after a rotation, just as for tenant relays. A tenant's own relay always wins. The API runs a sync loop with an IAM key that can touch only `faymail-*` tenants, identities and the shared configuration set. It makes one [SES tenant](https://docs.aws.amazon.com/ses/latest/dg/tenants.html) per FayMail tenant, with tenant-level suppression, and one Easy DKIM identity per verified domain, tagged with the FayMail tenant. A domain sends only once SES verifies it. An existing identity without our tag is marked as a conflict and is never used or deleted. Each message carries `X-SES-TENANT`, the shared configuration set and `faymail` and `faymail-tenant` message tags. Events arrive on one SNS topic at `/v1/callbacks/ses-platform`. The tag only chooses the tenant: the event is then matched under that tenant's row security like any other. The loop reads each SES tenant's reputation status. A pause becomes a sending hold with reason `provider`, and the end of the pause releases only that kind of hold. Deleting a domain or a tenant queues its SES resources in the sealed `ses_cleanup` table, and the loop removes them outside any transaction. With `FAY_PLATFORM_PROVIDER=resend` the platform target is `smtp.resend.com` with a sending-only key, and the `platform_relay` row records the provider. Resend has no tenants, so a second loop adds each verified domain of a platform tenant to the operator's Resend account with a full-access key read from a file only the FayMail user may read, asks Resend to verify it, and stores its records for the Domains page; the domain sends once Resend reports it verified. Before each create the domain is marked `creating`, so a create that lands but is not recorded is adopted on the next pass, while a domain already in the account otherwise is a conflict. A 403 on create is treated as the plan's domain limit: the domain is `refused`, the operator is emailed once, and it is tried hourly. A 429 ends the pass and the next waits for `Retry-After`; calls are paced under Resend's ten a second. Events reach `/v1/callbacks/resend-platform`, Svix-signed with the platform secret; the Message-ID FayMail set names the send, a sealed function returns its tenant only if that tenant has no relay of its own, and the event is matched under that tenant's row security. Deleted domains queue their Resend IDs in the sealed `resend_cleanup` table. SMTP replies that mention a rate limit or quota are retried rather than failed, whatever their code.

## 7. Deployment and operations

- **Local database** — The dedicated Compose file starts PostgreSQL with a named volume, health check and loopback-only port.
- **External database** — set `DATABASE_URL` in `.env` and omit Compose. Supply a separate migration owner URL to operator commands. Require verified TLS for remote connections. Run the same migrations in either mode.
- **Server** — `./deploy` builds one image and runs each process with only the credentials it needs. FayMail containers share the host network so that the API and database stay on loopback. Maddy reads the certificate that Caddy obtains. A `maintain` process holds the owner login for recipient exports and retention.
- **Shutdown** — On SIGTERM the API finishes open requests, and workers finish the job they hold. A send worker gets eight minutes, because stopping after DATA would leave an unknown outcome.
- **Restore** — A backup holds the database and local raw mail, but not the master key. A restore verifies checksums, marks unfinished sends unknown and moves mailbox cursors forward by a million.
- Track queue age, retry counts, ingestion errors, notification failures, provider rejections and per-tenant storage usage. Set alert thresholds. FayMail exposes these numbers through `GET /v1/admin` and logs, but sends no alerts. The master key cannot be rotated yet.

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
| 5 · Complete locally · Notifications and UI | Push, webhook, mailbox settings, key management, inbox and delivery history | Offline clients catch up. Invalid signatures, unsafe URLs, expired subscriptions and replay are covered. Real browser push services are still to be tested |
| 6 · Complete locally · Open-source release | Deployment guide, CI, backups, abuse controls and license | Fresh installations pass both database paths. Restore drill and tenant isolation tests pass |
| 7 · Complete locally · Richer sending | Cc, Reply-To and attachments in the API and dashboard | Files arrive byte for byte, replays are detected, files are removed with the content and an admin's retry is complete |
| 8 · Complete locally · IMAP and hosted mode | IMAP alongside the API, a product page, sign-up and sign-in by email, plans, trials and an operator console | Keys stay separate, flags and expunges are shared, quotas return, suspended tenants stop and expired trials move on. Real mail clients are still to be tested |
| 9 · Complete locally · Sending from mail apps | SMTP submission on 465 and 587 with the mail-app password, Bcc, inline images and failure notices | Read-only passwords and other senders are refused, resends are queued once, Bcc stays hidden and failures come back to the inbox. Real mail clients are still to be tested |
| 10 · Complete locally · Plans on the product page | Plan cards, footer links and a monthly sending limit | Cards and links are validated, the monthly limit refuses the next send and resets each UTC month |
| 11 · Complete locally · Send-only addresses | Addresses that send but have no inbox, with their own cap | Mail to them is refused, they take only send keys and their cap is separate from mailboxes |
| 12 · Complete locally · AI assistants | An MCP server at /mcp, a stdio bridge and Copy for AI in the dashboard | Tools follow the key's scope and REST rules, other origins are refused and the copied prompt holds no key. Live assistant clients are still to be tested |
| 13 · Complete locally · Paused accounts | Trials without a free allowance pause instead of suspending, with a dashboard banner, an upgrade link and owner emails | Sending and changes stop, reading continues for the grace period, then IMAP stops and new mail is deferred; a plan change ends the pause |
| 14 · Complete locally · Deleting paused accounts | Opt-in deletion of unpaid paused trials, with a notice before reading ends and warnings 30, 7 and 1 day before | Nothing is deleted while off, paying cancels, stored mail and every tenant row go, and the owner is told |
| 15 · Complete locally · Sending holds and new-account ramp | Opt-in holds for hard bounces and spam complaints over 7 days, operator holds, and a weekly-doubling daily limit for new accounts | Nothing is held while off, thresholds and minimums apply, queued mail waits, release restarts the count, owner and operator are told |
| 16 · Complete locally · Platform sending through SES | Tenants without a relay send through the operator's SES account, each as an SES tenant with a DKIM identity per domain; SES pauses become holds | Domains wait for DKIM, mail carries the tenant, events find their tenant, pauses hold and release only themselves, foreign identities are never used or removed. A live SES account is still to be tested |
| 17 · Complete locally · Batch sending | `POST /v1/send/batch` with up to 100 messages, queued whole or not at all | Validation, limits and suppressions name the failing message and queue nothing, replays return the same jobs, each message arrives once |
| 18 · Complete locally · Operator-managed sending | In hosted mode the operator sets each tenant's provider and callbacks; tenants see who sends for them | Tenant changes are refused, the console sets, replaces and removes a provider with audit entries, credentials never come back |
| 19 · Complete locally · Self-hosted Server page | Self-hosted admins see what the server runs and whether their provider is active | The relay reads as waiting until `./relay apply`, then active; hosted tenants are refused |
| 20 · Complete locally · Password sign-in | People sign in with an email and password and open every tenant and console they hold | Rules, lockout, reset links, sessions ending on a new password, key sign-in switched off |
| 21 · Complete locally · People and mailbox users | Admins add people; a mailbox user's password opens the dashboard and mail apps | Links go to recovery addresses, people change their own settings, removal cuts off mail apps |
| 22 · Complete locally · Two-step sign-in | A code by email, or a backup code, after the password | Codes once each, five tries, hourly limit, reset links stop at the second step, admin and operator resets |
| 23 · Complete locally · Hosted sign-up with a password | Sign-up chooses a password; owners sign in like everyone else | Existing sign-ins confirm their password, owners from before get a person, email sign-in links are gone |
| 24 · Complete locally · Platform sending through Resend | `FAY_PLATFORM_PROVIDER=resend` sends platform mail through the operator's Resend account, a Resend domain per verified domain | Records shown, readiness, the sending key, signed events kept to platform tenants, 429 waits, refusals alert once and retry, foreign domains untouched, key files private. A live Resend account is still to be tested |
| 25 · Complete locally · Budget packs | Paid accounts may let FayMail add recipient or storage packs at a limit, up to a monthly cap their owner agrees to; billing reads the packs | Off by default and on paid plans only, owner-only consent stored, packs at the monthly limit and for new mail, the cap refuses, monthly renewal and lapse with notices, billing listing |
| 26 · Complete locally · Folders and a Sent folder | IMAP folders with special use, APPEND, COPY and MOVE, copies of API sends in Sent, folders in the API and web inbox | Copies count toward storage and stay out of the API and webhooks, nothing partial past the quota, special folders protected, a sent copy once and only with room. Real mail clients are still to be tested |
| 38 · Complete locally · Sign-up invites | An operator command that lets one address create one account while sign-up is closed | Other addresses and used, expired, revoked or made-up invites get the same answer as none, when the link is requested and when the account is made |
| 37 · Complete locally · Replies only | A `mail:reply` key that reads a mailbox and answers only the sender of a received message; SPF, DKIM and DMARC results with each message | The server refuses other recipients over REST, MCP and batches, automatic mail, and answers past the limits; an earlier release refuses the key. Tried with one live assistant |
| 36 · Complete locally · Assistants that answer mail | A `mail:read_send` key for one mailbox, threaded answers over MCP and from the dashboard | Threads follow Message-ID and References, other mailboxes and unreadable mail are refused, a paused account reads but does not send. Live assistant clients are still to be tested |
| 35 · Complete locally · Operator overview | Daily counts across accounts in the console and API, from existing rows plus a sealed table for failed sign-ins and queue peaks | Numbers match the rows behind them, other keys are refused, no addresses or content, light, dark and phone |
| 34 · Complete locally · Public pages | Server-rendered home, pricing, API guide and self-hosting pages with share tags and structured data from this installation's settings | Raw HTML carries tags and content, structured data matches the visible text, nothing is indexed unless the operator opts in, private pages never are, no way in while sign-up is closed |
| 28 · Complete locally · Import mail from an export file | Takeout, mbox, zip and tgz uploads in checked pieces, read from storage without unpacking to disk, the same preview and copy as IMAP | Archive bombs refused, resumable upload and copy, files deleted on time, a server-wide cap on pending uploads |
| 31 · Complete locally · One-click unsubscribe | List-Unsubscribe with one-click POST on bulk sends to one recipient, a page that asks first, an `unsubscribed` suppression | Opening the link changes nothing, later bulk mail refused or held while other mail still goes, signed per purpose |
| 39 · Complete locally · Auto-forward | New mail goes on to mailboxes of the account, or to outside addresses that confirm | No forward without consent, no loops, failed sender checks stay, operator switch checked right before sending, body unchanged. No real provider or mail app tried yet |
| 42 · Complete locally · Bounce holds in two stages | Normal mail waits first, codes go on; refusal of domains that do not exist | Second stage, complaints and provider pauses stop everything, the operator hears about each stage and about the whole service, a DNS failure never refuses |
| 41 · Complete locally · Sending speed and urgent mail | Sends at once and recipients a second as settings, `priority` on the send API | Codes pass a queue on a slow provider, the limit per account is exact, accounts take turns, an earlier release still sends |
| 40 · Complete locally · DNS setup in two steps | One server-side list of a domain's records with what DNS has now, for the dashboard, Copy for AI, MCP and one reminder email | A failed lookup is never shown as missing, no second SPF or DMARC record is suggested, lookups run outside transactions with a shared limit and a ten-second cache |
| 30 · Complete locally · Domain Connect | Signed one-click links to the domain's DNS provider for verification, sending records and, separately, MX | Off without a provider id and key, nothing stored, guarded lookups with limits, signed state on return, MX never in the first click. No real provider tried yet |
| 29 · Complete locally · Open tracking | A signed 1×1 image in tracked HTML API sends, first and last open and a count per send, Recent sends and a page per send | Off by default, never in the Sent copy, SMTP or system mail, forged tokens ignored, no IP or device stored |
| 27 · Complete locally · Import mail over IMAP | Read-only IMAP import with a preview, keeping in step until the move is finished, a list of failed messages, operator switch | Nothing changed at the source, no copies or gaps after a restart, public addresses and TLS only, password sealed and deleted, no webhooks for imported mail. Real providers are still to be tested |

## 9. Owner decisions

- FayMail uses the MIT License.
- Finished sends, with their idempotency keys, finished notification jobs, and finished forwarding records and notices are deleted after 90 days. `FAY_RETENTION_DAYS` changes this. Unknown sends are never deleted.
- Received mail stays until a mail app expunges it or it is deleted from Trash, by hand or after `FAY_TRASH_DAYS` (30 by default). The API deletes only from Trash.
- The API is always on. IMAP is optional for the installation and for each mailbox, with its own key.
- Hosted mode has trials, a free allowance and plan cards on the product page but no billing. Paid plans are custom plans set by the operator. Budget packs are recorded for the operator's billing, never charged by FayMail.

Defaults are 1,000 recipients per tenant and day, 64 MiB of recovery space per tenant and 600 requests per client address and minute. The operator chooses each tenant's storage limit.
