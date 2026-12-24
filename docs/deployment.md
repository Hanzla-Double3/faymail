# Deploy FayMail on one Linux server

This guide runs the API, dashboard, workers, inbound mail and HTTPS on one server. The `deploy` script wraps Docker Compose.

**Tested so far:** clean installation, upgrade commands, backup and restore in containers on one machine, with PostgreSQL 16 and 17. A public server, a Let's Encrypt certificate and live Resend or SES accounts have not been tested. Try it with a spare domain first.

## Before you start

- A Linux server with Docker, Compose v2.24 or later, Python 3 and a public IPv4 address. Running needs at least 1 GB of memory. Building the image needs about 2 GB of memory and 5 GB of disk.
- Inbound ports 25, 80 and 443, and 993, 465 and 587 to offer mail apps. Some hosting companies block port 25 until you ask.
- A hostname for the server, such as `mail.example.org`, with an A record. FayMail uses it for the dashboard, API and inbound mail. Add an AAAA record only if all three ports work over IPv6.
- Run `deploy` as an ordinary user who can use Docker. The containers run under that user's ID.

## Install

```sh
git clone https://github.com/Hanzla-Double3/faymail.git
cd faymail
./deploy init mail.example.org
./deploy up
./deploy tenant-create "Example" 10737418240
```

This builds the newest code. To run a release without building it, check out its tag after `cd faymail`, for example `git checkout v0.1.0`. After `init`, add the `FAY_IMAGE=` line from the [release page](https://github.com/Hanzla-Double3/faymail/releases) to `.env`. Images are for amd64 and arm64.

`init` writes `.env` with new random secrets and a local PostgreSQL 17. **Copy `FAY_MASTER_KEY` to a password manager now.** Without it, a backup's provider credentials and webhook secrets cannot be read.

`tenant-create` prints the tenant's ID and an admin key once. The number is the tenant's storage limit in bytes. Keep the key for programs. To sign in to the dashboard yourself, run:

```sh
./deploy invite you@example.org --operator --tenant TENANT_ID --print
```

Open `https://mail.example.org` followed by the printed `/app#/password/…` path, choose a password, and follow the pages to claim a domain, create a mailbox and issue keys. `--operator` also opens the operator console; `--tenant` can be repeated. Without `--print`, the link is emailed instead, which needs `FAY_PUBLIC_URL` and `FAY_SYSTEM_SEND_KEY`. Links from `invite` work once, within 7 days. Running it again for the same address adds what is missing and sends a new link.

### Sign-in

People sign in to the dashboard with their email address and a password of 12 to 128 characters. FayMail refuses the 10,000 most common passwords of that length and passwords containing the address. **Forgot password?** emails a one-hour link when `FAY_PUBLIC_URL` and `FAY_SYSTEM_SEND_KEY` are set. Choosing a password ends the person's other sessions. Ten wrong passwords in 15 minutes lock that sign-in for 15 minutes, and each client address gets 60 attempts an hour. Failures are logged by the `api` container as `Failed sign-in: service=web ip=203.0.113.7 failures=3`, so the fail2ban filter below covers them too. The operator console lists who signs in and when they last did.

Admins add people on the **People** page: other admins by email, and mailbox users who sign in as a mailbox's address. A mailbox user's password also signs in IMAP and SMTP for that mailbox; give them a recovery address, where their password links go. New people get a link to choose a password, emailed when the server can send mail and otherwise shown once to the admin. **Send password link** emails a new one, never to the admin. **Your account** lets each person change their password and recovery address; changing the recovery address tells the old one. A mail app that is already connected stays connected after a password change until it reconnects; remove the person to cut it off at once.

Each person can turn on **two-step sign-in** in **Your account** when the server can send mail. After the password, a six-digit code goes to their recovery address, or sign-in address without one. Ten backup codes, shown once, finish a sign-in when no code arrives. It protects the dashboard only; mail apps keep using the password. If someone loses both, an admin can turn it off on the **People** page for people who sign in only to that tenant. The operator can turn it off for anyone under **Sign-ins** in the console. The person is emailed when that happens.

Pasting an API key into the sign-in page still works while `FAY_KEY_SIGNIN` is unset or `on`. Once everyone has signed in with a password, set `FAY_KEY_SIGNIN=off` and run `./deploy up`: keys then work only for programs, and the sign-in page offers only email and password.

### Offer IMAP

Add `FAY_ACCESS=api,imap` to `.env`, open ports 993, 465 and 587, and run `./deploy up`. The mail-app service reads mail over IMAP on 993 and takes outgoing mail on 465 (TLS) and 587 (STARTTLS), with Caddy's certificate for `FAY_HOSTNAME`. Admins then turn mail apps on for each mailbox. A mailbox user added on the **People** page signs in to mail apps with their own address and password; admins can also create a separate mail-app password from the mailbox's page. Set `FAY_IMAP_HOST` if apps should use another name that the certificate covers. Set `FAY_SMTP_ADDR=off` or `FAY_SUBMISSION_ADDR=off` to close a sending port. Sending from apps uses the tenant's relay, like the API. Apps can create folders; Sent, Drafts, Archive, Junk and Trash exist from the start. The API's sync and webhooks cover only the INBOX. On a mailbox's page, **Keep copies in Sent** stores what the API sends there as well; it is on from the start for mailboxes that use mail apps. Copies count toward storage.

### Offer mail imports

Add `FAY_IMPORTS=on` to `.env` and run `./deploy up`. This starts the `import-worker` service, which copies mail from other providers over IMAP with TLS. Admins then find **Start an import** on each receiving mailbox's page. `FAY_IMPORTS_PER_ACCOUNT` (3) limits running imports per account and `FAY_IMPORT_WORKERS` (4) how many the worker runs at once; at most two connect to one provider host at a time. App passwords are sealed with the master key and deleted when an import ends, or after 30 days at the latest. In hosted mode imports also need **Importing mail** turned on in the platform settings; it starts off. Imported mail counts toward storage and sends no webhooks.

The same page also takes an uploaded export file: a Google Takeout `.zip` or `.tgz`, a `.zip` of `.mbox` files, or one `.mbox`. The browser sends it in 8 MiB pieces, so a proxy in front of the API must accept request bodies of at least 9 MB (the bundled Caddy allows 18 MB). Pieces are kept in the configured storage under `imports/` and read back by the import worker; nothing is unpacked to disk. `FAY_IMPORT_UPLOAD_BYTES` (20 GiB) limits one file and `FAY_IMPORT_UPLOADS_TOTAL_BYTES` (50 GiB) all uploads not yet deleted across accounts. A file is deleted when its copy finishes or is cancelled, 7 days after a failure, 2 days after its last piece if the upload is abandoned, and 30 days after copying starts at the latest; `maintain cleanup` and the worker both sweep them.

### Run it as a hosted service

Add these to `.env` and run `./deploy up`:

```sh
FAY_MODE=saas
FAY_PUBLIC_URL=https://mail.example.org
FAY_PRODUCT_NAME=Example Mail
```

Create a tenant for yourself, a mailbox such as `hello@example.org` and a send key for it, then add `FAY_SYSTEM_SEND_KEY=` with that key and run `./deploy up` again. Sign-up links, password links and sign-in codes come from that mailbox. Run `./deploy invite you@example.org --operator`, choose a password from the emailed link, and open sign-up on the Platform settings page. Sign-up stays closed until you do.

**One account while sign-up is closed.** `./deploy signup-invite create EMAIL` prints a link that lets that address, and no other, go through the normal sign-up once, within 7 days. The link is shown only then, since the database keeps a digest of it. `./deploy signup-invite list` shows every invite and the account it made, and `./deploy signup-invite revoke ID` ends one. Someone without a valid invite gets the same answer whether or not an address is invited.

**Public pages.** Hosted mode serves a home page, `/pricing`, `/docs` and `/self-hosting`. Your product name, address, plans, mail app settings and policy links fill them in on the server, so link previews and crawlers read the same page as people. While sign-up is closed they say that accounts are by invitation and show no sign-up form or plan buttons. Search engines are told to skip every page until you set `FAY_INDEX=on`; `/sitemap.xml` and `/llms.txt` then appear as well. The dashboard, password and invitation links, unsubscribe pages and the API always send `X-Robots-Tag: noindex`. While the free allowance is off, plan cards called Free or priced at zero are hidden everywhere public; a card with "trial" in its name stays while trials are on. The note under the plans is shown as you wrote it. Set `FAY_OWNER_NAME`, and `FAY_OWNER_URL` for a link, to name the company behind the service, `FAY_SUPPORT_EMAIL` to say where people can ask for an account, and `FAY_HOME_NOTE` for one short line of plain text on the home page. To open the operator console in a browser, sign in as a person invited with `--operator`; this also works with `FAY_KEY_SIGNIN=off`. A CDN can add its own rules to `robots.txt`, so check what it serves.

When **Offer a free allowance** is off, accounts pause at the end of their trial. Owners are emailed a week and a day before, and when it happens. A paused account can sign in and read its mail for a grace period (30 days by default), but cannot send or change anything. After the grace period, new mail is deferred and later bounced. Nothing is deleted unless you set **Delete after days**. Then owners are warned 30, 7 and 1 day before, and the account is deleted with its mail. Paying, or any plan change, cancels it. Run `./relay apply` after an account with relay settings is deleted. Set **Upgrade link** on the Platform settings page to your billing page: the dashboard shows it on every page of a paused account, with `?tenant=` and the account's ID added. After payment, your billing system ends the pause with `PUT /v1/platform/tenants/{id}` and a new plan, or `{"paused": false}`.

Before opening sign-up, set **Sending holds** and **New accounts** on the Platform settings page. They match a typical acceptable use policy: hold at 4% hard bounces, or 0.1% spam complaints with at least 2, over 7 days once 50 recipients have been sent; a ramp of 14 days starting at 100 a day. Set **Alert address** to hear about every automatic hold. Bounces hold in two stages. Over the limit, normal mail stops while urgent sends, such as sign-in codes, go on. At twice the limit with at least 20 bounces, everything stops, as it does at once for complaints, an SES pause or your own hold. Mail already in the queue is not lost and goes out after the release; the time of the hold does not count towards the 24 hours after which FayMail gives up. New mail is refused with `sending_held`. The owner and the alert address are told at each stage. The alert address also gets a daily email while the mail of all accounts through your own provider is together above the limit, because providers judge your whole account. Holds rely on delivery callbacks, so set them up for every relay. Release a hold from the tenant's page once the cause is fixed. The ramp covers only accounts made after you turn it on, so existing accounts keep their limits.

**Budget packs** are off until you turn on **Offer budget packs** on the Platform settings page. They apply only to accounts on the Custom plan. An account's owner (or any admin, if you choose) can then let FayMail add a pack instead of refusing at the monthly recipient limit or holding new mail when storage is full, up to a monthly cap they choose and agree to. You set each pack's size and the price label owners see; the consent sentence names both, and your note follows it. FayMail never charges: it records every pack, emails the owner a daily summary, when the cap is reached, and when storage packs run out at the start of a month (the account is then read-only for new mail until there is room, and nothing is deleted). Your billing system reads the packs of a month with `GET /v1/platform/packs?month=YYYY-MM`, optionally with `&tenant=`. Storage packs renew each month while the space is used, so they appear again with `renewed: true`.

### Change the Compose settings

To change container settings such as memory limits, write your own Compose file and name it in `.env`. `./deploy` applies it after FayMail's files on every command, including upgrades.

```yaml
# limits.yaml
services:
  api: {mem_limit: 512m}
  receive: {mem_limit: 256m}
  send-worker: {mem_limit: 256m}
```

```sh
echo FAY_COMPOSE_OVERRIDE=limits.yaml >> .env
./deploy up
```

`./deploy compose config` shows the combined result. The sending relay is a separate Compose project. Set `FAY_RELAY_OVERRIDE=FILE` in the environment when running `./deploy relay` to change it. An override can also undo FayMail's protections, such as the read-only file system, so change only what you need.

### Use your own PostgreSQL

Skip `init`. Copy `.env.example` to `.env`, run `chmod 600 .env`, fill in both database URLs and the master key, and set `FAY_HOSTNAME`. Create the two logins as described in the [setup guide](../SETUP.md#1-pick-one-postgresql-setup). `./deploy up` then starts everything except a database.

### Behind Cloudflare or another CDN

FayMail limits sign-in attempts per client address. Behind a CDN, the bundled Caddy sees the CDN's address for everyone, so name the CDN's ranges and the header that carries the real address:

```sh
# The lists have no final line break, so print one after each.
ranges=$(for list in ips-v4 ips-v6; do curl -fsS https://www.cloudflare.com/$list; echo; done | tr -s '\n' ' ')
echo "FAY_TRUSTED_PROXIES=\"$ranges\"" >> .env
echo FAY_CLIENT_IP_HEADER=CF-Connecting-IP >> .env
./deploy up
```

The header is trusted only from those ranges. Without `FAY_CLIENT_IP_HEADER`, Caddy reads the right-most `X-Forwarded-For` entry from a trusted proxy. Refresh the ranges when the CDN changes them. Firewall bans such as fail2ban cannot stop web traffic that arrives through the CDN, since every connection comes from the CDN; the in-app limits still apply per client. Mail and IMAP do not pass through the CDN.

### Use your own proxy and mail server

If another web server or Maddy already uses ports 25, 80 and 443, add this to `.env` before `./deploy up`:

```sh
FAY_EDGE=own
```

`./deploy up` then runs everything except Caddy and the inbound Maddy, also on upgrades. On an existing installation it removes those two containers and keeps the data. Both must be replaced, because the bundled Maddy uses Caddy's certificate. Sending still uses FayMail's separate relay container, which publishes no ports.

**Proxy.** Forward one HTTPS hostname, from the root path, to `http://127.0.0.1:8080`. [The bundled Caddyfile](../config/Caddyfile) is an example.

- Allow request bodies of 18 MB.
- Put the address of the client last in `X-Forwarded-For`. Caddy does this by default. In nginx use `proxy_set_header X-Forwarded-For $remote_addr;`. The request and sign-in limits rely on it.
- Behind Cloudflare or another CDN, that address is the CDN's, shared by everyone. Make the proxy take the real one from the CDN's header, trusting it only from the CDN's ranges, or one bot's wrong passwords would block every user's sign-in. In Caddy, add `trusted_proxies static RANGES`, `trusted_proxies_strict` and `client_ip_headers CF-Connecting-IP` to the global `servers` options, and `header_up X-Forwarded-For {client_ip}` inside `reverse_proxy`. In nginx use `set_real_ip_from` for each range with `real_ip_header CF-Connecting-IP;`.

A proxy in a container cannot reach the host's loopback address. Let the API listen on the gateway address of the proxy's Docker network instead:

```sh
docker network inspect -f '{{(index .IPAM.Config 0).Gateway}}' NETWORK
echo FAY_API_HOST=172.18.0.1 >> .env   # the address printed above
```

Use a network with a fixed subnet, because Docker can assign another one when it recreates the network. The host firewall must allow that network to connect to port 8080. Every container on it can then reach the API over plain HTTP, so keep untrusted ones off. FayMail refuses to listen on public addresses and on `0.0.0.0`.

**Mail server.** Your server delivers over LMTP to the Unix socket `.local/sockets/inbox.sock`. For Maddy, copy the `target.lmtp`, `target.queue`, `table.chain catchall` and `destination_in` blocks from [the bundled configuration](../config/maddy.prod.conf), and mount two directories:

| Directory | Mount as | Purpose |
|---|---|---|
| `.local/sockets` | `/sockets` | The LMTP socket. FayMail replaces it on restart, so mount the directory and not the file |
| `.local/routes` | `/routes`, read-only | Updated every minute. Refuse the addresses in `closed`, accept those in `recipients` and any address at a domain in `catchall`, and refuse every other address |

The mail server must run with the same user ID as FayMail, since only that user can open the socket. Keep a queue in front of it, so that mail waits while FayMail restarts. Your server also decides which senders to refuse. FayMail has no junk folder and delivers everything it receives.

**Sender checks.** FayMail shows the SPF, DKIM and DMARC results that your mail server writes in `Authentication-Results`, above its own `Received` line. With `FAY_EDGE=own`, set `FAY_EDGE_HOSTNAME` to the name at the start of that header, which for Maddy is its `hostname`, unless it equals `FAY_HOSTNAME`. With another name the results stay empty.

**IMAP.** The bundled Caddy normally supplies the certificate for IMAP. With `FAY_EDGE=own`, put your own certificate and key under `.local`, readable by FayMail's user, and name them in `.env`. The paths are relative to the FayMail directory. FayMail picks up renewed files by itself.

```sh
FAY_ACCESS=api,imap
FAY_IMAP_TLS_CERT=.local/tls/fullchain.pem
FAY_IMAP_TLS_KEY=.local/tls/privkey.pem
```

## DNS for each mail domain

The Domains page leads through two steps: **1 Verify domain**, then **2 Add records**. It lists every record and shows whether DNS has it. Sending records appear only after step 1. Until they are found, a banner stays on the overview and Domains pages, and the account's owner gets one reminder email an hour after verifying (this needs `FAY_SYSTEM_SEND_KEY` and an owner address).

| Step | Record | Value | Purpose |
|---|---|---|---|
| 1 | TXT `_faymail.example.org` | Shown in the dashboard | Proves ownership |
| 2 | DKIM (required for sending) | Shown in the dashboard for platform sending, or by your own Resend or SES account | Lets the provider sign mail for the domain |
| 2 | TXT `_dmarc.example.org` (recommended) | `v=DMARC1; p=none` | Tells receivers how to treat forgeries. Keep an existing record |
| 2 | MX `example.org` (to receive) | `mail.example.org`, priority 10 | Delivers mail to this server |

**SPF.** Platform sending through SES needs no SPF record on the domain: bounces go to Amazon's own address, and DKIM is what DMARC checks. Resend needs one on its `send.` subdomain, which is in the list. A domain may have only one SPF record, so never add a second.

New mailboxes start to receive within about two minutes. No command is needed.

## Turn on sending

Save the provider credentials on the dashboard's **Sending** page, then run:

```sh
./deploy relay
```

Run it again whenever a tenant changes its provider settings. Register the delivery callback shown in [Delivery callbacks](../SETUP.md#delivery-callbacks) so bounces and complaints block further mail.

In hosted mode (`FAY_MODE=saas`) tenants cannot change providers. Set a tenant's own provider and delivery reports on its page in the platform console, or leave it on platform sending. The **Server** card on Platform settings shows what the server runs on.

### Send for your tenants through your own Amazon SES

Tenants without relay settings can send through your SES account. Each FayMail tenant becomes an [SES tenant](https://docs.aws.amazon.com/ses/latest/dg/tenants.html) with its own suppression list and reputation, so SES pauses one tenant instead of your whole account. Each verified domain becomes an SES identity with Easy DKIM. A domain sends once SES finds its three DKIM records, which the dashboard lists with the domain's other records. Until then the API answers `409 sending_domain_pending`.

In the SES region you choose, create:

1. A configuration set with an event destination that publishes bounces, complaints, deliveries, rejects and delivery delays to an SNS topic.
2. An HTTPS subscription from that topic to `https://mail.example.org/v1/callbacks/ses-platform`. FayMail confirms it.
3. SMTP credentials for sending.
4. An access key for an IAM user with only this policy. Replace `REGION`, `ACCOUNT` and `CONFIGURATION_SET`:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {"Sid": "Tenants", "Effect": "Allow",
     "Action": ["ses:CreateTenant", "ses:GetTenant", "ses:DeleteTenant", "ses:CreateTenantResourceAssociation", "ses:GetReputationEntity"],
     "Resource": "arn:aws:ses:REGION:ACCOUNT:tenant/faymail-*"},
    {"Sid": "Identities", "Effect": "Allow",
     "Action": ["ses:CreateEmailIdentity", "ses:GetEmailIdentity", "ses:TagResource", "ses:CreateTenantResourceAssociation"],
     "Resource": "arn:aws:ses:REGION:ACCOUNT:identity/*"},
    {"Sid": "DeleteOnlyFayMailIdentities", "Effect": "Allow",
     "Action": "ses:DeleteEmailIdentity",
     "Resource": "arn:aws:ses:REGION:ACCOUNT:identity/*",
     "Condition": {"Null": {"aws:ResourceTag/faymail-tenant": "false"}}},
    {"Sid": "SharedConfigurationSet", "Effect": "Allow",
     "Action": "ses:CreateTenantResourceAssociation",
     "Resource": "arn:aws:ses:REGION:ACCOUNT:configuration-set/CONFIGURATION_SET"}
  ]
}
```

Save the SMTP credentials as `{"username":"…","password":"…"}` and the access key as `{"access_key_id":"…","secret_access_key":"…"}` in two files under `.local`, readable only by the FayMail user. Add to `.env`:

```sh
FAY_PLATFORM_SES_REGION=eu-west-1
FAY_PLATFORM_SES_CONFIGURATION_SET=faymail-platform
FAY_PLATFORM_SES_TOPIC_ARN=arn:aws:sns:eu-west-1:ACCOUNT:faymail-platform
FAY_PLATFORM_SES_SMTP_FILE=.local/platform-ses/smtp.json
FAY_PLATFORM_SES_KEYS_FILE=.local/platform-ses/keys.json
```

Then run `./deploy up` and `./deploy relay`. Run `./deploy relay` again after rotating the SMTP credentials. A tenant that saves its own relay settings sends through them instead. FayMail never takes over a domain that is already an SES identity in your account: the dashboard shows it as unable to send. When SES pauses a tenant, FayMail holds its sending with the reason SES gives, and emails the owner and **Alert address**. FayMail releases that hold when SES lifts the pause, but never releases a hold you or the bounce checks set. Deleting a domain or an account removes what FayMail made in SES.

### Sending speed

A message takes as long as the provider needs to answer, often a few seconds, so speed comes from sending several at once. Set these in `.env` and run `./deploy up`:

| Setting | Default | Meaning |
|---|---|---|
| `FAY_SEND_WORKERS` | 4 | Messages in progress on the whole server, 1 to 64 |
| `FAY_SEND_PER_ACCOUNT` | 2 | Messages in progress for one account. From 3, the last place is kept for urgent sends |
| `FAY_PLATFORM_SEND_PER_SECOND` | no limit | Recipients a second through your own SES or Resend, for all accounts together |

At 3.5 seconds a message, 8 places for one account send about 135 messages a minute. Keep more workers than places for one account, so another account always finds a free one. SES counts recipients, not messages: set the limit a little below your account's sending rate. It applies to one send worker, so do not run several. Accounts that send through a provider of their own are not limited by it.

The send worker runs in 128 MB of memory with any of these settings. Messages with large files share it and take turns, usually one or two at a time; small ones do not wait for them.

Sends with `"priority": "urgent"` go before the account's other mail. Between accounts, the one with the fewest messages in progress goes first, so neither a long queue nor many urgent sends hold up others.

### Addresses that cannot exist

The API and mail apps refuse a recipient whose domain does not exist (`no_such_domain`) or takes no mail (`domain_takes_no_mail`), so a typing mistake shows at once and does not count as a bounce. FayMail asks DNS and remembers the answer for up to an hour. When DNS fails or needs more than 3 seconds, the mail is accepted. `FAY_CHECK_RECIPIENT_DOMAINS=off` turns this off, for example for domains only your provider can see.

### Or send for your tenants through your own Resend

Set `FAY_PLATFORM_PROVIDER=resend` to send platform mail through your Resend account instead of SES. FayMail adds each verified domain of a tenant on platform sending to Resend, with tracking off, and shows Resend's records on the tenant's Domains page: a DKIM TXT record at `resend._domainkey`, and an MX and an SPF TXT record at `send.`. A domain sends once Resend finds them. Until then the API answers `409 sending_domain_pending`.

> **Resend does not keep tenants apart.** SES tenants each have their own reputation and suppression list; Resend counts every tenant's bounces and complaints against your whole account, and can pause all of it. FayMail's bounce and complaint holds are the protection. Prefer SES when you host many tenants. With Resend, Platform settings cannot be saved without a bounce or complaint hold, and the API logs a warning at start while both are off. Set an **Alert address** too.

In Resend, create:

1. A **Full access** API key. FayMail uses it only for the Domains API.
2. A **Sending access** API key for SMTP. Without one, the full-access key also sends.
3. A webhook to `https://mail.example.org/v1/callbacks/resend-platform` with the `email.sent`, `email.delivered`, `email.delivery_delayed`, `email.bounced`, `email.complained`, `email.failed` and `email.suppressed` events. Copy its signing secret (`whsec_…`).

Save each key and the secret on its own in a file under `.local`, owned by the user that runs `./deploy` and readable only by it. `./deploy` refuses to start otherwise, and so does FayMail:

```sh
mkdir -p .local/platform-resend
printf '%s\n' 're_…' > .local/platform-resend/full
printf '%s\n' 're_…' > .local/platform-resend/send
printf '%s\n' 'whsec_…' > .local/platform-resend/webhook
chmod 600 .local/platform-resend/*
```

Add to `.env`, without any `FAY_PLATFORM_SES_` settings:

```sh
FAY_PLATFORM_PROVIDER=resend
FAY_PLATFORM_RESEND_REGION=eu-west-1
FAY_PLATFORM_RESEND_KEY_FILE=.local/platform-resend/full
FAY_PLATFORM_RESEND_SMTP_FILE=.local/platform-resend/send
FAY_PLATFORM_RESEND_WEBHOOK_SECRET_FILE=.local/platform-resend/webhook
```

`FAY_PLATFORM_RESEND_REGION` is where Resend sends from for new domains: `us-east-1` (the default), `eu-west-1`, `sa-east-1` or `ap-northeast-1`. Then run `./deploy up` and `./deploy relay`, and again after rotating a key.

Resend's plans limit how many domains an account has. When Resend refuses a domain, the tenant's Domains page says sending is on hold and the **Alert address** is emailed once. FayMail asks again every hour, so the domain is added once you upgrade the plan or remove domains you no longer use. FayMail checks domains at most a few times a second and waits as long as Resend asks when it rate-limits. Sending that Resend refuses for its rate limit or quota waits and is tried again instead of failing.

FayMail never takes over a domain that is already in your Resend account: the dashboard shows it as unable to send. Deleting a domain or an account removes the Resend domains FayMail added. To switch a running server between SES and Resend, wait until no mail is queued, change `.env`, then run `./deploy up` and `./deploy relay`. Domains then set up with the new provider before they send again.

## Operate

| Task | Command |
|---|---|
| Upgrade or roll back | See [below](#upgrade-and-roll-back) |
| See the services | `./deploy compose ps` |
| Follow logs | `./deploy compose logs -f api maddy` |
| Check stored mail and secrets | `./deploy verify` |
| Let someone sign in to the dashboard | `./deploy invite EMAIL [--operator] [--tenant TENANT_UUID]... [--print]` |
| Let one address sign up while sign-up is closed | `./deploy signup-invite create EMAIL`, `list`, `revoke ID` |
| Issue another admin key | `./deploy admin-key TENANT_UUID`, or **Keys → Create an admin key** in the dashboard |
| Issue or revoke the operator's platform key | `./deploy platform-key`, `./deploy platform-key revoke KEY_ID` |
| Stop everything | `./deploy compose down` |

Stopping can take a few minutes while the send worker waits for a provider's answer. `compose down -v` deletes the local database.

The `maintain` service updates the recipient list every minute and cleans up once a day. It also ends expired trials. It deletes finished sends, their idempotency keys, finished notification jobs and finished forwarding records after 90 days. Change this with `FAY_RETENTION_DAYS`, or keep everything with 0. Sends with an unknown outcome are never deleted. Received mail is deleted only when a mail app expunges it or it is deleted from Trash. Mail left in Trash is deleted after 30 days; change this with `FAY_TRASH_DAYS`, or keep it with 0.

Watch these things with your own monitoring:

- `https://mail.example.org/healthz` returns 200 while the API and database work.
- Free disk space. Mail, the database and the queue all stop when the disk is full.
- `recovery`, `unresolved_sends` and `exhausted` notifications in `GET /v1/admin`.
- Port 25 from outside, and the certificate's expiry date. Restart Maddy with `./deploy compose restart maddy` if it still presents an old certificate after Caddy renews it.

## Upgrade and roll back

Read the [release notes](https://github.com/Hanzla-Double3/faymail/releases) first. Then, with the version you want:

```sh
./deploy backup
git fetch --tags
git checkout v0.1.0
./deploy up
./deploy relay
```

If `.env` sets `FAY_IMAGE`, change it to the same release before `./deploy up`. Without `FAY_IMAGE`, `./deploy up` builds the image from the checked out files. Deploying from `main` with `git pull` also works, but `main` can be ahead of the last release.

To roll back, run the same commands with the previous release. Mail, keys and queued sends stay. The database keeps the newer release's additions, which the previous release ignores. Only going back **one** release is tested. `./deploy up` refuses a version that cannot use the database and changes nothing. In that case, restore the backup made before the upgrade, which loses the mail received since. Versions from before the first release cannot be returned to without a backup either.

## Back up and restore

```sh
./deploy backup /mnt/backups
```

This saves a database dump and, for local storage, all raw messages with checksums. It runs while the services are up. Mail in S3 is not included, so use versioning or replication on the bucket. Nothing is uploaded, encrypted or deleted for you. The files contain private mail. Copy them to another machine and keep the master key somewhere else.

Back up `.env` separately too. The Maddy queue is not included. It normally holds mail for seconds, and up to three days during an outage.

To restore, install the same or a newer FayMail version on a server with an empty database and an empty `.local/objects`. Use the same or a newer major PostgreSQL version. Put the original `FAY_MASTER_KEY` in `.env`, then run:

```sh
./deploy restore /mnt/backups/20260115T030000Z
./deploy up
./deploy relay
```

A restore checks every message against its checksum. It also does the following:

- Marks sends that were still waiting as unknown, because they may have gone out after the backup. An admin decides on each one.
- Skips a million message numbers per mailbox, so that clients with newer cursors do not miss new mail.
- Ends all dashboard sessions.

Keys or suppressions changed after the backup return to their old state. **Revoke any key again that you revoked since then.** Practise a restore on a spare server before you depend on it.

## What protects the server

- Only Caddy (80 and 443), Maddy (25) and, if offered, the mail-app service (993, 465 and 587) accept outside connections. The API and local database listen on loopback, unless you give the API [another private address](#use-your-own-proxy-and-mail-server).
- Containers run as your user with a read-only file system and no extra privileges. Caddy and the IMAP service keep one capability, to bind their ports. Only `maintain` and commands you start hold the database owner login.
- Each client address gets 600 HTTP requests per minute, set by `FAY_RATE_LIMIT`. An IPv6 /64 counts as one client. Add no other proxy or CDN in front of Caddy, since all its visitors would share one limit.
- Maddy limits connections and messages, accepts only active mailboxes and never relays. It refuses senders whose domain cannot receive mail, and mail that a domain's DMARC policy says to reject.
- Suspicious mail that is not refused is delivered normally. FayMail has no spam filter, virus scanner or junk folder. The `Authentication-Results` header in the raw message holds the SPF, DKIM and DMARC results.
- The mail-app service blocks an address for 15 minutes after ten failed sign-ins. It logs each failure as `Failed sign-in: service=imap ip=203.0.113.7 failures=3` (or `service=smtp`), without the login name, so a tool such as fail2ban can ban for longer with a filter like `^Failed sign-in: service=\S+ ip=<HOST> `. Read the log with `docker logs` on the `imap` container. Dashboard sign-ins log the same line with `service=web` from the `api` container.
- Tenants have storage limits, a daily recipient limit and a limit on attachments waiting to be sent. Waiting attachments use database space, up to 250 MiB per tenant.

Anyone who can use Docker on this server, or read `.env`, controls all mail on it.
