# Working on FayMail

FayMail is a multi-tenant Rust mail API built on stock Maddy. **Phases 1–8 are complete locally.** Live checks for sending, browser push and a public server are still open. Read [PHASES.md](PHASES.md) for verified scope, [ARCHITECTURE.md](ARCHITECTURE.md) for design decisions and [SETUP.md](SETUP.md) for commands and API examples.

## Code map

| Area | Start here |
|---|---|
| CLI and generated Maddy tables | [src/main.rs](src/main.rs), [config/maddy.conf](config/maddy.conf) |
| SMTP lab and private LMTP sessions | [src/transport.rs](src/transport.rs), [compose.yaml](compose.yaml) |
| PostgreSQL roles, migrations and key issuance | [src/db.rs](src/db.rs), [migrations](migrations), [compose.db.yaml](compose.db.yaml) |
| HTTP routing, grants and tenant administration | [src/api.rs](src/api.rs), [src/api/admin.rs](src/api/admin.rs) |
| Ingestion, retries, recovery and object storage | [src/inbox.rs](src/inbox.rs), [src/storage.rs](src/storage.rs) |
| Cursor sync and downloads | [src/api/mail.rs](src/api/mail.rs) |
| Send API, idempotency and limits | [src/api/send.rs](src/api/send.rs) |
| Send worker and SMTP outcomes | [src/outbound.rs](src/outbound.rs) |
| Outbound Maddy configuration | [src/relay.rs](src/relay.rs), [relay](relay), [compose.relay.yaml](compose.relay.yaml) |
| Resend and SES callbacks | [src/api/callbacks.rs](src/api/callbacks.rs) |
| Notification modes, subscriptions, history and replay | [src/api/notifications.rs](src/api/notifications.rs) |
| Notification worker, Web Push and destination checks | [src/notify.rs](src/notify.rs), [src/push.rs](src/push.rs), [src/guard.rs](src/guard.rs) |
| Dashboard sessions | [src/api/session.rs](src/api/session.rs) |
| IMAP server, parser and MIME structure | [src/imap](src/imap) |
| Hosted mode, sign-up and email sign-in | [src/api/signup.rs](src/api/signup.rs), [src/api/pages.rs](src/api/pages.rs), [web/landing.html](web/landing.html), [web/pages](web/pages) |
| Platform operator console and plans | [src/api/platform.rs](src/api/platform.rs), [migrations/0010_saas.sql](migrations/0010_saas.sql), [web/platform.js](web/platform.js), [web/overview.js](web/overview.js), [src/counts.rs](src/counts.rs) |
| Dashboard pages and their response headers | [web](web), [src/web.rs](src/web.rs), [DESIGN.md](DESIGN.md), [PRODUCT.md](PRODUCT.md) |
| Retention, restore steps and integrity checks | [src/maintain.rs](src/maintain.rs) |
| Request limit | [src/limit.rs](src/limit.rs) |
| Server deployment, backup and restore | [deploy](deploy), [compose.prod.yaml](compose.prod.yaml), [config/maddy.prod.conf](config/maddy.prod.conf), [docs/deployment.md](docs/deployment.md) |
| API contract | [openapi.yaml](openapi.yaml) |
| Credential encryption | [src/secrets.rs](src/secrets.rs) |

## Working rules

- Keep the API as the primary mail access. IMAP and SMTP submission are optional, per mailbox, and use their own `mail:imap` key, which must never open an HTTP route or session. Only a key with `can_send` may submit. Mail from apps goes through the same `enqueue` as the API, with origin `smtp`. Preserve separate mailbox read, send and IMAP keys. Derive tenant, mailbox and From address from authenticated grants.
- Keep platform tables out of the runtime role's grants. Reach them only through the `fay_platform_*` and sign-up functions. Plan tenants must not change their own limits.
- IMAP deletes go through the `removing` state: return quota in the tenant transaction, delete the object after commit, then mark it `removed`. Never reuse a UID.
- Use the restricted runtime role and transaction-local tenant context. Keep the owner URL for operator commands. Add new numbered migrations for schema changes and update grants and row-security checks in `src/db.rs`.
- Keep each release able to run on the next one's database. Migrations may add tables, columns with defaults and functions. Remove, rename or tighten something only one release after the code stopped using it, and then set `schema_support.oldest` to that migration's number. A function the previous release calls keeps its signature.
- Keep the tenant-before-mailbox lock order. Publish a cursor, quota charge and event atomically. Perform object storage and provider requests outside that transaction.
- Never resend automatically once `data_at` is committed. Maddy 0.9.8 reports a lost provider response as 450 or 554, so `outbound.rs` matches its synthetic messages and records `unknown`. Recheck those strings when upgrading Maddy.
- Queued files live in `sends.attachments` and are described by `content->'attachments'`. Setting `content` to NULL removes them through a trigger. Give new `Content` fields a default and skip them when unused, or stored idempotency digests and queued jobs break.
- Keep the credential version in each relay socket name. Activate changes with `./relay apply`. Do not use SIGUSR2, since Maddy 0.9.8 ignores signals after its first reload.
- Route incoming mail by envelope recipient. Preserve Bcc isolation, raw bytes and per-recipient LMTP status. Keep retry handling independent of sender-supplied Message-ID.
- Preserve local storage as the default and S3-compatible storage as optional. Test both for changes to ingestion or retrieval.
- Use synthetic mail and disposable test resources. Keep credentials, real messages, `.env` and `.local/` out of version control. The supplied Maddy lab is offline. `serve` captures fixtures and `receive` persists mail. They use the same socket.
- Keep UI work in vanilla JavaScript and Tailwind CSS. After changing `web/app.src.css` or any class name, run `npm ci && npm run build` in `web/` and commit `app.css`. Cargo embeds the result and does not need npm.
- Build pages with the `h()` helper in `web/ui.js`, which writes text nodes. Only the server-sanitized `html` field may use `mailHtml`. Keep the Content Security Policy free of `unsafe-*`.
- Session requests must name their key in `X-FayMail-Key`. This header is the cross-site request check, so never accept a cookie without it and never add a CORS grant for it.
- Send webhook and push requests only through `Guard`. Keep addresses, subjects and content out of notification payloads.
- Cleanup must never delete unknown sends. A restore must mark unfinished sends unknown and move cursors forward.
- Update `openapi.yaml` with every route change. A unit test compares them.
- Native APNs and FCM are deferred. The project uses the MIT License.

## Verification

Run from the repository root with Rust, Python 3, OpenSSL, Docker and Compose available.

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
python3 tests/transport.py
python3 tests/foundation.py
python3 tests/storage.py
python3 tests/inbox.py
python3 tests/sending.py
python3 tests/forwarding.py
python3 tests/notify.py
python3 tests/dashboard.py
python3 tests/connect.py
python3 tests/domains.py
python3 tests/imap.py
python3 tests/saas.py
python3 tests/deploy.py
python3 tests/rollback.py
```

Pull requests run the deploy and rollback suites only when they touch deployment, migrations, the database setup or the mail-app service; `main` always runs every suite. `rollback.py` upgrades from the newest earlier tag and goes back. It needs the repository's tags and is skipped before the first release. `FAY_PREVIOUS` names another commit.

`notify.py` needs the Python `cryptography` package. `dashboard.py`, `connect.py` and `domains.py` also need `playwright` and an installed Chromium or Chrome. Set `FAY_SHOTS` to a directory to save screenshots. The Python suites create temporary resources. DNS answers and provider endpoints are simulated. Report which checks ran and distinguish local results from live-provider verification.

## Release

Release only when the owner asks. Set the version in `Cargo.toml` and `Cargo.lock` and merge that to `main`. Then run `scripts/release-tag 0.1.0` as a command on its own, not chained after the merge: it checks that `origin/main` carries that version in both files, that the tag is new and that CI on `main` passed for that commit, then pushes the tag. Note anything unusual about a release in [CHANGELOG.md](CHANGELOG.md). The [release workflow](.github/workflows/release.yml) waits for CI on `main` to pass for that commit instead of repeating it, publishes the image to GitHub's registry and creates the release. Never move a published tag.

## Next implementation

No phase is planned after Phase 8. Agree on new work with the owner first. Before relying on FayMail in production, run the [live-provider checks](PHASES.md#phase-4--sending--complete-locally) with controlled accounts.

When a phase changes, update [PHASES.md](PHASES.md), the architecture status and relevant setup examples together.
