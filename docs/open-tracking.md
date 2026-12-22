# Open tracking

Open tracking shows when a sent message was opened. It is off for every mailbox until an admin turns it on under **Mailboxes → (address) → Open tracking**.

## What FayMail does

When a mailbox tracks opens, FayMail adds a 1×1 transparent image to the HTML of each message it sends from that address through the API, the dashboard's compose page or a batch. The image's address is the server's public URL (`FAY_PUBLIC_URL`) followed by `/o/` and a signed token that names the send. When a mail app loads the image, FayMail records the time.

A message is tracked only when all of these hold:

- the mailbox tracks opens;
- the request did not set `"track_opens": false`;
- the message has an HTML part;
- at least one recipient is outside the account's own mailboxes;
- the server has a public URL.

FayMail never tracks:

- mail sent from mail apps over SMTP, because FayMail does not change what a mail app built;
- text-only mail;
- sign-in codes, password links and other mail FayMail sends itself.

The copy kept in the Sent folder is the message as written, without the image.

## What is stored

For each tracked send, FayMail keeps:

- when the image first loaded;
- when it last loaded;
- how many times it loaded, up to 1,000.

Loads within 10 seconds of each other count once. No IP address, user agent, device or location is stored, and nothing goes to a third party. A token that does not verify gets the same image and changes nothing.

A send is one message, even with several recipients, so an open by any recipient counts. Send one message per recipient to see who opened it. A batch does this.

The first open triggers the `send.status` webhook event, when the mailbox's webhook has send events on. Fetch the send to read the opens.

## How accurate it is

Opens are a hint, not proof that someone read the message.

- **Apple Mail Privacy Protection** loads every image through Apple's proxy when the message arrives, whether or not it is read. So do some security scanners.
- FayMail marks an open as **possibly automatic** (`open_possibly_automatic`) when it came within 30 seconds of delivery.
- **Gmail** loads images through its own proxy and caches them, so later opens by the same person may not show.
- Many mail apps block images until the reader allows them. Those opens are never seen.

## Consent

Tracking opens collects information about your recipients. In many places, including the EU and the UK, you need their consent or another legal basis, and you should say so in your privacy notice. Leave tracking off for mailboxes that send personal mail.

## API

- `PUT /v1/admin/mailboxes/{id}` with `"track_opens": true` or `false`. It answers 409 `open_tracking_unavailable` when the server has no public URL.
- `"track_opens": false` on a `POST /v1/send` or batch message leaves that message untracked.
- `GET /v1/send/{id}`, and for admins `GET /v1/admin/sends/{id}`, return `track_opens`, `opened_at`, `last_opened_at`, `opens` and `open_possibly_automatic`.
- `GET /v1/admin/sends` lists the account's sends, newest first. The dashboard shows them under **Sending → Recent sends**.

Click tracking is not offered.
