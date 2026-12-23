# Auto-forward

A mailbox can pass its new mail on to up to 5 other addresses. Off until an admin adds one under **Forwarding** on the mailbox's page, or with `POST /v1/admin/mailboxes/{id}/forwarding/targets`.

## Two kinds of address

- **A mailbox of the same account** gets the message directly, with one header added. Nothing is sent through a provider and nothing counts toward sending limits. Mailboxes cannot forward in a circle.
- **Any other address** first gets an email with a link and must confirm on that page. The link works for 7 days to confirm, and afterwards always stops the forwarding. An address is asked at most once a day. After it has confirmed for one mailbox of your account, you can add it to another at once, and it confirms each one. An account sends at most 10 such emails a day. On the page the person can also choose never to be asked again, by any account on the server.

The account's owner is emailed when an address is added, stopped or paused, when copies are no longer kept, and when mail is waiting because of a limit. This needs `FAY_SYSTEM_SEND_KEY`.

## What the outside address receives

The message comes from the forwarding mailbox, as `Their Name via mailbox`, because other servers refuse mail that claims to be from a domain it was not sent by. Answers go to the original's Reply-To, or else to its sender. The original's subject, date, To, Cc and text stay, and the body with its attachments is passed on byte for byte. `X-Original-From` names the original sender. The mail app's unsubscribe button stops the forwarding.

## What is not forwarded

Such mail stays in the mailbox, and the page counts it by reason:

- mail that failed the sender checks: DMARC must pass or, for a domain without DMARC, SPF or DKIM. Outside forwards also need the results to be there;
- mail that a spam filter in front of FayMail marked with `X-Spam-Flag`, `X-Spam-Status` or `X-Spam` above the first Received line;
- mail to made-up addresses that only the catch-all took;
- bounces and delivery reports;
- mail that was already forwarded by this mailbox, passed three forwarding mailboxes or comes from this mailbox's own address, so it cannot go round in circles.

FayMail has no spam filter of its own. Spam that passes the sender checks is forwarded, and complaints about it count against whoever sends the mail. For that reason a hosted server (`FAY_MODE=saas`) allows outside addresses only for accounts where the operator switched it on, on the tenant's page of the platform console. Self-hosted servers allow them unless the operator switches it off there. Switching it off also stops mail that is already queued.

## Keeping a copy

By default a copy stays in the mailbox. Without one, new mail moves to Trash once every address has it: a mailbox of the account at once, an outside address when the provider reports the delivery. This therefore needs [delivery callbacks](../SETUP.md#delivery-callbacks); without them the mail stays. Mail that was in the mailbox before the switch is never touched, nor is mail that arrives while an address is waiting for confirmation or paused.

## Limits

- One mailbox sends at most `FAY_FORWARD_DAILY` (500) outside forwards in 24 hours. The account's own sending limits apply too. What is over a limit waits for up to 24 hours and then stays in the mailbox.
- The first hard bounce or spam complaint pauses an address. After a bounce an admin can resume it; after a complaint the person must confirm again, and an admin must first take the address off the blocked list under **Sending**.
- `FAY_RETENTION_DAYS` (90) also deletes finished forwarding records and notices.

## For operators

Outside addresses need `FAY_PUBLIC_URL`, for the links under `/f/`, and the name your mail server signs its results with (`FAY_EDGE_HOSTNAME`). A proxy that passes on only listed paths needs `/f/` and `/forwarding.js`.

`faymail forward-declined` lists the addresses that chose never to be asked again, and `faymail forward-declined remove ADDRESS` takes one off when that person asks for it. The platform settings page does the same.
