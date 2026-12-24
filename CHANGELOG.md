# Changelog

Each release's notes are on its [GitHub release](https://github.com/Hanzla-Double3/faymail/releases). This file records what those pages cannot.

## 0.1.39

- Bounce holds have two stages. Over the limit, normal mail is held and `"priority": "urgent"` goes on (`urgent_allowed` in `sending_held`). At twice the limit with at least 20 bounces, everything is held. Complaints, SES pauses and operator holds stop everything, as before.
- Fixed: the time an account is held no longer counts towards the 24 hours after which a waiting send gives up. Before, a forward that waited longer was dropped on release, and other mail failed at the first temporary refusal.
- The alert address hears daily while the mail of all accounts through the operator's own provider is together above the bounce limit.
- Sends to a domain that does not exist are refused with `422 no_such_domain`, and to one with a null MX with `422 domain_takes_no_mail`. If DNS fails, the mail is accepted. `FAY_CHECK_RECIPIENT_DOMAINS=off` turns this off.

Migration 0040 changes functions and adds a trigger. An earlier release still runs on the database; there a first-stage hold stops urgent sends too.

## 0.1.38

- Send API: `"priority": "urgent"` puts sign-in codes and links before the account's other waiting mail. One recipient only, and not together with `unsubscribe`. Sends show their `priority`. FayMail's own codes and links are urgent.
- `FAY_SEND_WORKERS` (4) and `FAY_SEND_PER_ACCOUNT` (2) set how many messages are sent at once. From 3 per account, one place is kept for urgent sends. `FAY_PLATFORM_SEND_PER_SECOND` limits recipients a second through the operator's own SES or Resend; without it there is no limit, as before.
- Fixed: in earlier releases, several large messages at once could stop the send worker. With a memory limit of 128 MB, four messages with 10 MB of files were enough. Every send in progress was interrupted, and some could end as `unknown`. Large messages now share a fixed memory budget and take turns, and small ones pass them. This needs the new `compose.prod.yaml` as well as the image.
- Accounts now take turns: the one with the fewest messages in progress goes first.

Migration 0039 adds two columns, an index and a function. An earlier release still runs on the database, without the priority.

## 0.1.37

- Auto-forward: an outside address that confirmed for one mailbox of an account can be asked for another one at once, so one person can take the mail of several mailboxes the same day. Each mailbox still needs its own confirmation, an address that has not confirmed is still asked once a day, and one that declined is never asked. The refusals `asked_today` and `too_many_confirmations` say when to try again (`again_at`, `Retry-After`).
- Domains page: an MX record that uses another name of this server, with no address elsewhere, counts as found.

- The operator's charts keep the keyboard focus and the chosen day when the window changes size.

No migration and no new settings.

## 0.1.36

DNS setup in two steps ([Phase 40](PHASES.md)): the Domains page leads from verifying a domain to its sending records, shows for each record whether DNS has it, recommends DMARC and says when SPF is not needed. A banner stays until the domain can send, and the account's owner gets one reminder email. Adds migration 0038. A rollback to 0.1.35 loses only these pages and the reminder.

- New route `GET /v1/admin/domains/{domain}/records` and MCP tool `check_domain`. The MCP tools' `records` have new fields, and now include DMARC.
- A proxy that forwards only listed paths needs `/domains.js`.
- The reminder needs `FAY_SYSTEM_SEND_KEY`, platform sending and an owner address. One email per domain, never for domains verified before this release.
- Domain Connect has a fifth template, `dmarc`. Operators who use Domain Connect submit it like the others; without it the record is there to copy.

## 0.1.35

Auto-forward ([Phase 39](PHASES.md), [guide](docs/forwarding.md)): new mail in a mailbox also goes to other mailboxes of the account, or to outside addresses that confirm once. Adds migration 0037. After a rollback to 0.1.34 nothing is forwarded, and forwards that were waiting stay unsent.

- **Hosted servers (`FAY_MODE=saas`) allow outside addresses only where the operator switches it on**, on the tenant's page of the platform console. Self-hosted servers allow them.
- Outside addresses need `FAY_PUBLIC_URL` and the name your mail server signs its results with (`FAY_EDGE_HOSTNAME`, by default `FAY_HOSTNAME`). A proxy that forwards only listed paths needs `/f/` and `/forwarding.js`.
- `FAY_FORWARD_DAILY` (500) limits outside forwards of one mailbox in 24 hours.

Also: the relay's and the bundled Maddy's unused `/data` is now kept in memory, so replacing those containers leaves no unnamed volumes behind. If you run another Maddy that keeps its state in `/data`, do not copy that setting. The library that cleans HTML mail is updated for RUSTSEC-2026-0716, which FayMail's settings were not open to.

## 0.1.34

Sign-up invites ([Phase 38](PHASES.md)): `faymail signup-invite` lets one address create one account while sign-up is closed. Adds migration 0036. After a rollback to 0.1.33 invites stop being accepted. Links from `faymail invite` now last the week they promise; the daily cleanup removed them after a day.

## 0.1.33

Replies only ([Phase 37](PHASES.md)): a key scope `mail:reply` for AI assistants that reads one mailbox and can answer only the sender of a received message, with limits against loops; `answers` on `POST /v1/send`; and `authentication`, the SPF, DKIM and DMARC results, in `GET /v1/mail/{id}`. The results need the name your mail server writes in `Authentication-Results`: the bundled Maddy works as it is, and with your own (`FAY_EDGE=own`) set the new `FAY_EDGE_HOSTNAME` if that name is not `FAY_HOSTNAME`. Adds migration 0035. After a rollback to 0.1.32 keys with the new scope are refused everywhere, and answers they had queued still go out, without the `Auto-Submitted` header.

## 0.1.32

Assistants that answer mail ([Phase 36](PHASES.md)): a key scope `mail:read_send` that reads and sends as one mailbox, `in_reply_to` on the MCP tool `send_email`, and `references` in `GET /v1/mail/{id}`. Replies from the dashboard now join the thread they answer. Adds migration 0034. After a rollback to 0.1.31 keys with the new scope are refused everywhere and nothing else changes.

## 0.1.31

Fixes for hosted servers. No migration.

- `compose.prod.yaml` passes the settings of 0.1.30's public pages (`FAY_INDEX`, `FAY_OWNER_NAME`, `FAY_OWNER_URL`, `FAY_SUPPORT_EMAIL`, `FAY_HOME_NOTE`) and Domain Connect (`FAY_DOMAIN_CONNECT_*`) to the API. In `.env` they had no effect before. Remove any override you added for them.
- With the free allowance off, the public pages, `llms.txt` and `GET /v1/info` no longer mention a free plan: cards called Free or priced at zero are left out. A single plan card has its own layout.
- `FAY_OWNER_NAME` works without `FAY_OWNER_URL`, as plain text.
- Public and unsubscribe pages send `Cache-Control: no-transform`, so Cloudflare's email obfuscation leaves the addresses on them readable.

## 0.1.30

Public pages for hosted mode ([Phase 34](PHASES.md)): the home page is complete without JavaScript, `/pricing`, `/docs` and `/self-hosting` are new, and each has a title, description, canonical address, share image and structured data. **Every response now tells search engines not to index it unless `FAY_INDEX=on`**, so a hosted service that wants to be found must set it. `FAY_OWNER_NAME`, `FAY_OWNER_URL`, `FAY_SUPPORT_EMAIL` and `FAY_HOME_NOTE` are optional. A proxy that forwards only listed paths needs the new ones, with `/robots.txt`, `/sitemap.xml`, `/llms.txt`, `/openapi.yaml` and the `.png` files.

Operator overview ([Phase 35](PHASES.md)) in the platform console, with charts of daily sends, bounces, complaints, the queue, failed sign-ins and failed notifications, and `GET /v1/platform/overview`. Adds migration 0033. Queue and sign-in numbers start on the day you upgrade. After a rollback to 0.1.29 they stop being recorded and nothing else changes.

## 0.1.29

**Send later** in the dashboard's Compose page. No migration and no configuration change.

## 0.1.28

Scheduled sends ([Phase 33](PHASES.md)): `send_at` on sends and batches, and cancelling a waiting send. Revoking a key or removing a person returns how many of their scheduled messages remain and can cancel them. Adds migration 0032 and the send status `cancelled`, which send webhooks can now report. After a rollback to 0.1.27, scheduled sends still go out on time but cannot be cancelled.

## 0.1.27

Aliases and catch-all ([Phase 32](PHASES.md)). Adds migration 0031 and two Maddy route tables, `closed` and `catchall`, which `routes-db` writes. The bundled Maddy configurations use them. With `FAY_EDGE=own`, aliases work with the old configuration, since they are listed in `recipients`, but a catch-all needs the new `table.chain catchall` and `destination_in` blocks from [maddy.prod.conf](config/maddy.prod.conf). After a rollback to 0.1.26, aliases and catch-alls stop receiving mail; their rows stay.

## 0.1.26

One-click unsubscribe for bulk mail ([Phase 31](PHASES.md)): `"unsubscribe": true` on a send to one recipient. Adds migration 0030 and the public route `/u/{token}`, which a proxy in front of the API must pass through. The link needs `FAY_PUBLIC_URL`. Before 0.1.26, an `unsubscribed` suppression does not exist; after a rollback to 0.1.25 such an address is blocked for all mail until an admin unblocks it.

## 0.1.25

Domain Connect ([Phase 30](PHASES.md)): one-click DNS setup at providers that have the operator's templates. Off unless `FAY_DOMAIN_CONNECT_ID` and `FAY_DOMAIN_CONNECT_KEY_FILE` are set, so upgrading changes nothing. No migration. See [Domain Connect](docs/domain-connect.md).

## 0.1.24

Open tracking ([Phase 29](PHASES.md)), off for every mailbox until an admin turns it on. Adds migration 0029 and the public image route `/o/{token}`, which a proxy in front of the API must pass through. Tracking needs `FAY_PUBLIC_URL`. See [open tracking](docs/open-tracking.md).

## 0.1.23

Importing mail from an uploaded export file ([Phase 28](PHASES.md)): a Google Takeout `.zip` or `.tgz`, a `.zip` of `.mbox` files, or one `.mbox`. Adds migration 0028 and the settings `FAY_IMPORT_UPLOAD_BYTES` and `FAY_IMPORT_UPLOADS_TOTAL_BYTES`. A proxy in front of the API must accept 9 MB request bodies for the upload pieces. Imports stay off unless turned on as for 0.1.22.

## 0.1.22

Importing mail from other providers over IMAP ([Phase 27](PHASES.md)), first published here. Fixes Finish pressed during a sync pass: the pass kept its lease, so the last pass waited up to 10 minutes. Now the lease is released and the last pass starts at once. Importing stays off until the operator sets `FAY_IMPORTS=on` and, in hosted mode, turns on **Importing mail** in the platform settings. Adds migration 0027.

## 0.1.21 — never published

CI on `main` caught the Finish bug above for the tagged commit, so the release workflow published nothing. The tag stays.

## 0.1.20 — never published

The `v0.1.20` tag was pushed by mistake on a commit whose `Cargo.toml` still said 0.1.19. The release workflow refused it at its version check, so no image or release exists. Tags are never moved, so the tag stays and 0.1.21 is the release that follows 0.1.19. Releases are now tagged with `scripts/release-tag`, which checks that the version bump is on `main` first.
