# FayMail development setup

This guide runs FayMail from source on your own machine and explains each API. To run it on a server, use the [deployment guide](docs/deployment.md). The [OpenAPI file](openapi.yaml) lists every route, and [examples](examples) has small clients.

Use Linux, current stable Rust and the BIND `dig` utility. Run commands from the repository root. The Rust API runs on the host and binds only to loopback. Keep this development service private. The administration API uses bearer keys. A [dashboard](#8-dashboard) is served at the same address.

## 1. Pick one PostgreSQL setup

**Local Compose** generates random secrets in a new mode-0600 `.env`. It refuses to overwrite an existing file. The default database port is 55439. Override it with `FAY_DB_PORT` when generating settings.

```sh
python3 scripts/init-local.py
docker compose -f compose.db.yaml up -d --wait
```

The database uses a named volume. Stop it with `docker compose -f compose.db.yaml down`. Initial role creation runs on first initialization only. Preserve the credentials and master key when restarting.

**Existing PostgreSQL** uses a dedicated database and two logins. Create a migration owner with permission to create tables in public and an ordinary application login with no ownership, elevated privileges or role memberships. Use [the environment example](.env.example) to configure both URLs and a random 32-byte hex master key. Use URL-encoded passwords. Non-loopback PostgreSQL connections require `sslmode=verify-full`. Add `sslrootcert=/path/to/ca.pem` when a private CA is needed.

The migration command grants the application login access to the FayMail tables. The API checks that row-level security applies to its connection. The operator commands use the owner connection. Keep `MIGRATION_DATABASE_URL` and Compose passwords out of the runtime environment in deployed installations. Store the master key separately from database backups. Losing it makes saved relay credentials and webhook secrets unusable and invalidates push subscriptions.

## 2. Bootstrap

```sh
cargo build --locked
target/debug/faymail migrate
target/debug/faymail tenant-create "Example" 1073741824
target/debug/faymail api
```

The second argument to tenant-create is the tenant-wide byte limit. Save the returned JSON token securely when it is printed. Only its hash and a short prefix are retained. Use `target/debug/faymail admin-key TENANT_UUID` to issue another admin token, then revoke the old key through the API. The default API port is 8080. Override with `FAY_API_PORT`.

## 3. Provision a mailbox

In another terminal, set `ADMIN_KEY` to the token using a secret manager or interactive shell input. The following Bash example assumes a domain you control.

```bash
read -rsp "Admin key: " ADMIN_KEY
echo
fay_request() {
    curl -sS --fail-with-body -X "$1" "http://127.0.0.1:8080/v1/$2" \
        -H "Authorization: Bearer $ADMIN_KEY" -H "Content-Type: application/json" \
        "${@:3}"
}
fay_request GET me
fay_request POST admin/domains -d '{"domain":"example.org"}'
```

Publish the exact TXT value at the returned record name. After DNS propagation, run the following commands with your own domain. Verification uses the system resolver and requires an exact match. Only one tenant can verify a domain. Pending claims do not block another owner.

```bash
fay_request POST admin/domains/example.org/verify
fay_request POST admin/mailboxes -d '{"address":"hello@example.org","quota_bytes":104857600}'
fay_request GET admin
```

Use the returned mailbox UUID to issue a key. Save each token at creation. Use `mail:read` for inbox access or `mail:send` for sending. Only a read key can include `push_register:true`.

```bash
fay_request POST admin/keys -d '{"mailbox_id":"MAILBOX_UUID","scope":"mail:send","expires_in_seconds":86400}'
fay_request POST admin/keys -d '{"mailbox_id":"MAILBOX_UUID","scope":"mail:read","push_register":true}'
```

Add `"from_name":"Example Support"` to a send key to set the display name in From. It is fixed for that key, so issue another key for another name.

Use the mailbox token as the bearer credential for `POST /v1/mailboxes/{mailbox_id}/access` with a body such as `{"scope":"mail:send"}`. This checks the grant and returns the bound address. Invalid, expired or revoked keys return 401, incorrect scopes 403 and inaccessible mailbox IDs 404. A disabled mailbox blocks its keys until reactivation.

### Other routes

All admin paths require the tenant's admin key. Never pass a tenant ID in the request body.

| Method and path | Body or result |
|---|---|
| GET /v1/me | Current tenant, key ID, mailbox binding and grant |
| GET /v1/admin | Tenant, domains, mailboxes, key metadata, relay settings and last 50 audit entries |
| PUT /v1/admin/quota | `{"quota_bytes":1073741824}` |
| PUT /v1/admin/mailboxes/{id} | Replace settings with `{"active":true,"quota_bytes":null}`. Null or omitted quota clears the mailbox cap |
| PUT /v1/admin/relay | Self-hosted only; in hosted mode the operator sets it from the console. Resend uses `{"provider":"resend","password":"API_KEY"}`. SES uses `{"provider":"ses","region":"us-east-1","username":"SMTP_USER","password":"SMTP_PASSWORD"}` |
| POST /v1/admin/keys/admin | `{"password":"..."}` from a signed-in admin's dashboard session only; returns a new admin key once |
| DELETE /v1/admin/keys/{id} | Revoke a key by its UUID |

Use positive integer byte limits. The tenant cap always applies. Delivery checks both limits atomically. Relay credentials are encrypted with XChaCha20-Poly1305 and bound to tenant, provider and region. Saving settings does not contact the provider. They take effect after `./relay apply`, described in [section 6](#6-send). Until then the dashboard's Sending page shows the provider as **Waiting for relay restart**, and the Server page lists the commands. Credentials cannot contain quotes, backslashes, dollar signs or braces.

Run `target/debug/faymail routes-db` after provisioning to export active, verified recipients and mock relay sender lists to the [offline lab](docs/transport-lab.md). This replaces the lab's generated TOML-based lists. Stop Maddy before changing relay assignments. A mailbox without a relay remains receive-only in the lab.

## 4. Raw mail storage

Storage is installation-wide. Local disk is the default under `.local/objects`. Set `FAY_STORAGE_DIR` to a private persistent directory to change it. For S3-compatible storage, set `FAY_STORAGE=s3` plus the bucket, region and credentials shown in [.env.example](.env.example). Supply an HTTPS endpoint for custom services and enable path-style addressing if required. Use an existing private bucket with read, write and delete access under `mail/`. Plain HTTP is accepted only for loopback test servers.

```sh
target/debug/faymail storage-check
```

This writes, reads, compares and deletes a synthetic message under generated tenant, mailbox and object UUIDs. An invalid backend fails instead of silently switching storage. Changing the backend does not migrate data. Phase 1 captures stay local under `.local/capture`. The receiver and API use the same storage adapter.

## 5. Receive and sync

Apply migrations again when upgrading. Run the API and receiver as separate processes with the same runtime database URL and storage settings. The receiver needs no owner credentials. Stop the offline `serve` fixture before starting `receive` since both bind `.local/sockets/inbox.sock`.

```sh
cargo build --locked
target/debug/faymail migrate
target/debug/faymail routes-db
target/debug/faymail receive
```

In a second terminal, run `./lab up -d` and `target/debug/faymail api`. This Maddy configuration is private and offline. It accepts local SMTP over a Unix socket, queues the message and delivers to the persistent LMTP receiver. Test with a verified address that you provisioned. Use the same working directory for all processes.

```sh
python3 - <<'PY'
import sys
sys.path.insert(0, "tests")
from transport import send
send("inbound", "sender@outside.test", [("hello@example.org", 250)], "First message")
PY
```

Use the mailbox's read token. The server derives the mailbox and tenant from the key. Admin and send keys cannot read mail.

```bash
read -rsp "Inbox key: " INBOX_KEY
echo
fay_inbox() {
    curl --fail-with-body -sS "http://127.0.0.1:8080/v1/mail/$1" \
        -H "Authorization: Bearer $INBOX_KEY" "${@:2}"
}
fay_inbox sync -H 'Content-Type: application/json' -d '{"last_email_id":"0","limit":50}'
fay_inbox 1
fay_inbox 1/raw -o first.eml
# Only if attachment 0 appears in the message details
fay_inbox 1/attachments/0 -o attachment.bin
```

- **POST /v1/mail/sync** accepts a decimal string cursor. Results are ordered by increasing mailbox ID sequence. Save `next_last_email_id` only after storing the page, then fetch another page while `has_more` is true. Empty pages preserve the supplied cursor. The default page contains up to 50 summaries, capped at 100.
- **GET /v1/mail/{id}** returns envelope sender, parsed sender, subject, Message-ID, received timestamp, byte count, plain text, optional sanitized HTML and attachment descriptors. HTML keeps formatting tags only. HTML over 512 KiB is omitted. Render text as text and isolate HTML in a sandbox. A `parse_warning` flags damaged mail. Raw bytes remain available.
- **GET /v1/mail/{id}/raw** downloads the stored MIME bytes. **GET /v1/mail/{id}/attachments/{part}** downloads the decoded attachment by zero-based part number. Both use server-generated filenames and force binary downloads. The original display name is untrusted metadata. Missing or corrupt stored objects return 503. Mail outside the key's mailbox is inaccessible.

### Capacity and recovery

Each ready copy consumes its raw MIME byte count in the tenant and mailbox counters. Byte-identical retries from the same envelope sender to the same mailbox within 48 hours share one copy. This may combine genuinely identical deliveries. Maddy normally adds a distinct Received header to new SMTP transactions.

Mail over quota or addressed to a recently disabled mailbox is held separately. The default emergency allowance is 64 MiB per tenant, adjustable with `FAY_RECOVERY_BYTES` on the receiver. Held mail remains private and has no sync ID. Monitor receiver logs and `GET /v1/admin` under `recovery`. If the allowance is exhausted the recipient gets temporary LMTP status 452. Unknown routes and storage outages return 451. Monitor the Maddy queue before retry exhaustion. The lab deliberately uses short retry intervals.

After raising a quota or reactivating a mailbox, use the admin token to run `POST /v1/admin/mailboxes/{id}/recover`. Each call promotes up to 100 copies, oldest first, stopping at the first that cannot fit. Repeat until `remaining` reaches zero. A released copy receives a new cursor and a durable event. That event triggers the mailbox's [notifications](#7-notifications).

Run `target/debug/faymail cleanup` with the operator URL and the original storage settings to remove discarded objects and unfinished uploads older than 24 hours. It also deletes accepted and failed sends with their idempotency keys, and finished notification jobs, after `FAY_RETENTION_DAYS` (90 by default, 0 keeps them). Held mail, ready mail and unknown sends stay. `faymail maintain` runs this daily and updates the recipient list every minute. `faymail verify` compares all stored mail with its checksums. Back up the raw store with PostgreSQL. Keep the configured backend, directory or bucket stable. There is no automatic storage migration. The current implementation is append-only.

## 6. Send

Sending uses a second Maddy container with outbound network access. **With real credentials, these steps deliver real mail.**

1. Verify your domain with Resend or SES, then save the credentials with `PUT admin/relay`.
2. Start the worker alongside the API. It needs only the runtime database URL.
3. Run `./relay apply` as the operator. It needs the owner database URL and master key. It renders `.local/relay/maddy.conf` with mode 0600, checks it and restarts the relay. Submissions in progress finish first.

```sh
cargo build --locked
target/debug/faymail migrate
target/debug/faymail send-worker
# In another terminal
./relay apply
./relay logs -f
```

Run `./relay apply` again after any tenant changes its relay settings. Until then, that tenant's jobs stay queued with `relay_not_deployed`. Other tenants' jobs wait during the short restart. `./relay down` stops the relay.

```bash
read -rsp "Send key: " SEND_KEY
echo
curl --fail-with-body -sS http://127.0.0.1:8080/v1/send \
    -H "Authorization: Bearer $SEND_KEY" -H "Content-Type: application/json" \
    -H "Idempotency-Key: order-123-receipt" \
    -d '{"to":["buyer@example.net"],"subject":"Receipt","text":"Thanks for your order."}'
curl --fail-with-body -sS http://127.0.0.1:8080/v1/send/SEND_UUID -H "Authorization: Bearer $SEND_KEY"
```

To queue up to 100 messages in one request, post an array to `/v1/send/batch`. The answer lists the jobs in order as `{"data":[…]}`. The batch is queued whole or not at all, and an error names the failing message: `{"error":"recipient_suppressed","index":2}`. Each message's idempotency key is the batch key plus `/` and its position, so `order-123/0` is the first. Batches take no attachments.

```bash
curl --fail-with-body -sS http://127.0.0.1:8080/v1/send/batch \
    -H "Authorization: Bearer $SEND_KEY" -H "Content-Type: application/json" \
    -H "Idempotency-Key: reminders-2026-12-21" \
    -d '[{"to":["a@example.net"],"subject":"Reminder","text":"See you at 10."},
         {"to":["b@example.net"],"subject":"Reminder","text":"See you at 11."}]'
```

Supply `text`, `html` or both, up to 1 MiB together. `Idempotency-Key` is required. Reuse it when retrying a request whose response you missed.

| Optional field | Value |
|---|---|
| `cc` | More recipients. `to` and `cc` can have 50 distinct addresses together, and `to` needs at least one. Everyone sees both lists |
| `reply_to` | One address that receives replies instead of the mailbox |
| `in_reply_to` | The `message_id` of the message you are answering, with or without angle brackets |
| `references` | Up to 50 earlier Message-IDs of the thread, oldest first. `in_reply_to` is added if it is missing |
| `priority` | `urgent` for sign-in codes and links: they go before the account's other waiting mail. One recipient only, not with `unsubscribe`. Otherwise `normal` |
| `attachments` | Up to 20 files, 10 MiB together. Each has a `name`, base64 `content` and an optional `content_type` |

```bash
jq -n --rawfile file <(base64 -w0 invoice.pdf) '{to: ["buyer@example.net"], cc: ["accounts@example.net"],
    reply_to: "billing@example.org", subject: "Invoice", text: "Your invoice is attached.",
    attachments: [{name: "invoice.pdf", content_type: "application/pdf", content: $file}]}' |
    curl --fail-with-body -sS http://127.0.0.1:8080/v1/send \
        -H "Authorization: Bearer $SEND_KEY" -H "Content-Type: application/json" \
        -H "Idempotency-Key: order-123-invoice" --data-binary @-
```

To match replies to a message, store the `message_id` that `GET /v1/send/{id}` returns and compare it with `In-Reply-To` in the reply's raw message. Resend keeps the Message-ID that FayMail writes, so it is known once the message is submitted. Amazon SES replaces it. There `message_id` stays null until the first delivery event arrives, and [callbacks](#delivery-callbacks) must be set up.

Each recipient in that response has a `delivery` state and, after a bounce, refusal or complaint, a `reason` such as `{"type":"permanent","detail":"smtp; 550 5.1.1 unknown user"}`. `detail` is the provider's wording.

FayMail deletes its copy of the files once the outcome is final. Providers have their own size limits and refuse some file types, such as programs. Such a message ends as `failed`.

| Response | Meaning |
|---|---|
| 202 | Queued, or the existing job for a repeated key |
| 409 `idempotency_key_reused` | The key was used with different content |
| 413 `content_too_large` | The text or the files are over their limit |
| 409 `relay_not_configured` | The tenant has no relay settings and the operator offers no platform sending |
| 409 `sending_domain_pending` | The tenant sends through the operator's SES, and SES has not yet found the domain's DKIM records |
| 422 `recipient_suppressed` | A recipient bounced, complained or was blocked |
| 422 `no_such_domain` | A recipient's domain does not exist, usually a typing mistake. Show it at the address field |
| 422 `domain_takes_no_mail` | A recipient's domain says it takes no mail |
| 403 `sending_held` | Sending is held after too many bounces or complaints, or by the operator. After bounces, sends with `"priority": "urgent"` may still go: `GET /v1/me` then shows `urgent_allowed`. This is about the account, not the address: nothing was stored, so keep the message and send it again later with the same `Idempotency-Key`. Receiving and reading still work |
| 429 `daily_recipient_limit` | The tenant reached its UTC daily limit, which is lower for new accounts while a ramp is set |
| 429 `attachment_backlog_full` | The tenant has 250 MiB of files in unfinished sends. Settle unknown sends or wait |
| 429 `too_many_uploads` | The tenant has four requests over 3 MiB in progress. Try again shortly |

The [architecture](ARCHITECTURE.md#6-sending-through-maddy) describes each status. Retries start after `FAY_SEND_RETRY_SECONDS`, double up to an hour and stop after 24 hours. [How much is sent at once](docs/deployment.md#sending-speed) is a setting.

### Sending administration

| Method and path | Body or result |
|---|---|
| PUT /v1/admin/sending | `{"daily_recipients":1000}`. Zero blocks new sends |
| POST /v1/admin/sends/{id}/resolve | `{"action":"retry"}`, `"accepted"` or `"failed"` for an unknown send. Check the provider's log first, since a retry can deliver a second copy |
| POST /v1/admin/suppressions | `{"address":"user@example.net"}` |
| DELETE /v1/admin/suppressions/{address} | Allow the address again |

`GET /v1/admin` lists unknown sends, suppressions, callback settings and send counts by status.

### Delivery callbacks

Expose only the callback paths through an HTTPS reverse proxy. Both commands return the path to register.

**Resend** — Create a webhook for the `email.*` events and save its signing secret.

```bash
fay_request PUT admin/callbacks -d '{"provider":"resend","signing_secret":"whsec_..."}'
```

**Amazon SES** — Create a standard SNS topic with `SignatureVersion` set to `2`, since FayMail rejects version 1. Save its ARN before adding the HTTPS subscription, which FayMail then confirms. Publish events to the topic from a configuration set, and give its name to FayMail as `"configuration_set":"NAME"` in `PUT admin/relay`. FayMail then names it on its own messages only. Without it, make the set the default for your SES identity. Give FayMail its own topic when other software sends from the same identity, because any permanent bounce or complaint on the topic blocks that address for the tenant. The API needs outbound HTTPS access to SNS.

```bash
fay_request PUT admin/callbacks -d '{"provider":"ses","topic_arn":"arn:aws:sns:us-east-1:123456789012:faymail"}'
```

### Forwarding

`POST /v1/admin/mailboxes/{id}/forwarding/targets` with `{"address":"ann@example.net"}` passes new mail on, after an address outside the account has confirmed. See [auto-forward](docs/forwarding.md).

## 7. Notifications

Run the worker alongside the API. It needs the runtime database URL, the master key and outbound HTTPS access.

```sh
target/debug/faymail notify-worker
```

Each mailbox uses one mode. Choose it in the dashboard or with an admin key.

```bash
fay_request PUT admin/mailboxes/MAILBOX_UUID/notifications -d '{"mode":"webhook","url":"https://example.com/hooks/mail"}'
fay_request PUT admin/mailboxes/MAILBOX_UUID/notifications -d '{"mode":"push"}'
fay_request PUT admin/mailboxes/MAILBOX_UUID/notifications -d '{"mode":"off"}'
```

### Webhooks

The first response for a URL contains `signing_secret`. Save it then, because it is not shown again. A new URL gets a new secret. Add `"rotate_secret":true` to replace the secret for the same URL. The URL must be public HTTPS on port 443.

FayMail sends this body with `FayMail-Timestamp` and `FayMail-Signature` headers.

```json
{"event_id":"…","type":"mail.received","mailbox_id":"…","email_id":"42"}
```

Add `"send_events":true` to the settings to hear about sent mail too. FayMail then calls the same URL when a send becomes accepted, failed, unknown or cancelled, and when the provider reports on delivery. Fetch `GET /v1/send/{id}` for the details. The option is off by default and stays as it is when you leave it out.

```json
{"event_id":"…","type":"send.status","mailbox_id":"…","send_id":"…"}
```

Verify the exact bytes before parsing them. This Python example rejects events older than five minutes.

```python
import hashlib, hmac, time

def verify(secret: str, headers, body: bytes) -> bool:
    timestamp = headers["FayMail-Timestamp"]
    if abs(time.time() - int(timestamp)) > 300:
        return False
    digest = hmac.new(secret.encode(), timestamp.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest("v1=" + digest, headers["FayMail-Signature"])
```

Return any 2xx status once the event is stored. The same event can arrive twice, so ignore an `event_id` you have already handled. Then fetch the message, or call `mail/sync` with your last cursor to pick up anything you missed.

### Browser push

Set `FAY_VAPID_SUBJECT` to a contact address such as `mailto:ops@example.org` for both the API and the worker. Then set the mailbox to push and issue a read key with `push_register:true`. Sign in to the dashboard with that key and choose **Notify this device** in the inbox. Browsers require HTTPS or localhost. This has not been tested with a real push service yet.

### History and replay

`GET /v1/admin/notifications` lists jobs with their last error. Filter with `?status=exhausted`. `POST /v1/admin/notifications/{id}/replay` queues an exhausted or cancelled job again. Retries start after `FAY_NOTIFY_RETRY_SECONDS`, double up to an hour and stop after 24 hours.

## 8. Dashboard

Start the API and open `http://127.0.0.1:8080/`. Paste an admin key for tenant settings, or a mailbox key for the inbox or sending. Use **Add another key** to work with several at once. Each key becomes a 12-hour session. Revoking the key ends it.

For remote access, put an HTTPS reverse proxy on its own hostname in front of the API and serve it from the root path. The session cookie requires HTTPS everywhere except loopback.

The compiled stylesheet is committed, so building FayMail does not need Node.js. To change the styles, run the following and commit `web/app.css`.

```sh
cd web
npm ci
npm run build
```

### Mail apps: IMAP and sending

Set `FAY_ACCESS=api,imap` for the API and run `faymail imap` with the same database and storage settings. Without a certificate it listens for IMAP on `127.0.0.1:1143`, and for sending on `127.0.0.1:1465` (TLS from the start) and `127.0.0.1:1587` (STARTTLS). Set `FAY_IMAP_ADDR`, `FAY_SMTP_ADDR`, `FAY_SUBMISSION_ADDR`, `FAY_IMAP_TLS_CERT` and `FAY_IMAP_TLS_KEY` to listen elsewhere, which requires TLS. Set `FAY_SMTP_ADDR` or `FAY_SUBMISSION_ADDR` to `off` to close a sending port. The API reads the same variables to show the ports, and `FAY_SMTP_PUBLIC_PORT` and `FAY_SUBMISSION_PUBLIC_PORT` override what it shows.

```sh
curl -sS -X PUT "$API/v1/admin/mailboxes/$MAILBOX_ID" -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' -d '{"active":true,"imap":true}'
curl -sS "$API/v1/admin/keys" -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' -d "{\"mailbox_id\":\"$MAILBOX_ID\",\"scope\":\"mail:imap\"}"
```

Log in with the mailbox address as the username and the returned token as the password, for both incoming and outgoing mail. A mailbox user added with `POST /v1/admin/people` (`{"mailbox_id":"…","recovery_email":"…"}`) can instead use their own sign-in password. Add `"can_send":false` for a password that can only read. Passwords made before sending existed stay read-only. The mailbox page in the dashboard shows the server details.

Sending needs a relay, as the API does. The From header must be the mailbox address, every To and Cc address must be in the envelope, and envelope recipients missing from the headers become Bcc. The app's Message-ID is kept and makes a resend after a lost reply harmless. When a message fails or bounces, a short "Not delivered" notice arrives in the sender's inbox.

### Hosted mode

```sh
FAY_MODE=saas FAY_PUBLIC_URL=http://localhost:8080 FAY_SYSTEM_SEND_KEY=fs_... faymail api
faymail platform-key
```

`FAY_PUBLIC_URL` is the address put into emailed links. `FAY_SYSTEM_SEND_KEY` is an ordinary send key for the mailbox that sends sign-up links, password links and sign-in codes. `platform-key` prints the operator's key once, for programs. To sign in to the console with a password, run `faymail invite you@example.org --operator` (add `--print` to print the link instead of emailing it). Turn on two-step sign-in afterwards in **Your account**; it needs `FAY_SYSTEM_SEND_KEY`. In the console you can open sign-up, set trial and free allowances, and write the product page's plan cards and footer links. Revoke it with `faymail platform-key revoke KEY_ID`. `FAY_PRODUCT_NAME` renames the product page.

## 9. AI assistants (MCP)

FayMail serves the [Model Context Protocol](https://modelcontextprotocol.io) at `/mcp` over streamable HTTP. Point an assistant at `https://mail.example.org/mcp` and give it a FayMail key as a Bearer token. The key's scope decides the tools:

| Key | Tools |
| --- | --- |
| admin | `list_domains`, `add_domain`, `verify_domain`, `check_domain` (the DNS records to add and whether each is found), `list_mailboxes`, `create_mailbox` (or a send-only address), `list_keys`, `create_key` (sensitive), `revoke_key` (destructive) |
| mail:send | `send_email`, `send_status`, `list_sent` |
| mail:read | `list_messages`, `read_message` |

Every tool calls the matching REST route with the same key, so the same limits, suppressions and audit trail apply. Give an assistant the narrowest key that does the job, and prefer a send key for one address over an admin key. Browsers may call `/mcp` only from `FAY_PUBLIC_URL`.

Desktop apps that start local MCP servers can use the bundled stdio bridge. It needs only the `faymail` binary and network access to the server:

```json
{"mcpServers": {"faymail": {"command": "faymail", "args": ["mcp", "--url", "https://mail.example.org"], "env": {"FAYMAIL_KEY": "fm_..."}}}}
```

The dashboard's **Copy for AI** button, on the Domains page and on the overview during setup, copies a prompt with the account's domains, the exact DNS records, the API and MCP addresses and short API notes. It never includes a key.

## 10. Repeatable checks

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
python3 tests/foundation.py
python3 tests/storage.py
python3 tests/transport.py
python3 tests/inbox.py
python3 tests/sending.py
python3 tests/forwarding.py
python3 tests/notify.py
python3 tests/dashboard.py
python3 tests/imap.py
python3 tests/saas.py
python3 tests/mcp.py
python3 tests/deploy.py
python3 tests/rollback.py
```

The Python suites require Docker, Compose, OpenSSL and Python 3.10+. `notify.py` also needs the `cryptography` package. `dashboard.py` needs `cryptography`, `playwright` and an installed Chromium or Chrome. `deploy.py` builds the image and installs it once per database setup and once behind a separate proxy and mail server. Pass `local`, `external` or `own` to run one. Its sender check needs working DNS. `rollback.py` deploys the previous release, upgrades it to this version and goes back. It is skipped when the repository has no earlier release tag. They use disposable test directories, PostgreSQL 17 through Compose, a standalone PostgreSQL 16 container, simulated DNS TXT responses, Adobe S3Mock, stock Maddy, a fake SMTP provider on an internal Docker network and a local HTTPS webhook receiver. They do not use live tenant accounts, external mail providers or a production bucket.
