# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

Vanilla JavaScript modules and compiled Tailwind CSS, embedded in the Rust API binary. No framework and no build step for people running FayMail.

## Users

Two equal audiences, confirmed by the owner:

- **Developers and tenant admins** set up domains, mailboxes, keys, relays and webhooks, and look into failed deliveries.
- **People reading mail** open a mailbox to read and send.

In hosted mode two more audiences appear: **visitors** on the product page deciding whether to sign up, and the **platform operator**, who sets trials and free allowances and manages tenants.

The key someone signs in with decides which area they see first.

## Product Purpose

FayMail gives each tenant API-based mailboxes on stock Maddy, sending through the tenant's own Resend or Amazon SES account.

## Operating Context

There are no user accounts. In hosted mode an account owner's email address receives sign-up and sign-in links, and each link issues an admin key. Admin, mailbox read and mailbox send keys are separate credentials. A person may hold several. The dashboard exchanges each key for a short server session, so page scripts never hold the key.

## Capabilities and Constraints

- An admin key cannot read mail. A platform key cannot read mail or change a tenant's mailboxes.
- An IMAP key is only a password for mail clients. It never signs in to the dashboard. The interface must not hide or blur that boundary.
- Secrets appear once, at creation.
- An `unknown` send may have reached the recipient. Never present it as failed or safe to repeat.
- `accepted` means accepted by the provider, not delivered.
- The server removes links, images and styles from HTML mail.
- Compose supports To, Cc, Reply-To, subject, plain text and up to 20 attachments totalling 10 MB. It has no BCC, formatting or saved drafts.

## Brand Commitments

Name: FayMail. The owner asked for a conventional, well-made developer tool, at the quality level of products like Resend or Linear.

## Evidence on Hand

Synthetic data only. No customers, benchmarks or testimonials exist.

## Product Principles

1. Say what happened and what to do next.
2. Keep credentials and mailbox access visibly separate.
3. Show uncertainty plainly.
