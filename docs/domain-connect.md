# Domain Connect

[Domain Connect](https://www.domainconnect.org) lets a person add FayMail's DNS records at their own DNS provider with one click. The Domains page looks up the domain's provider. If that provider has your templates, the page shows **Set up at (provider)**. The person signs in at their provider, sees each record and confirms. FayMail never gets access to their DNS.

It is off unless you set it up. Without it, the Domains page lists the records to copy, as before.

## What people see

- **A new domain**: one button adds the `_faymail` TXT record. Back on the Domains page, FayMail checks DNS every 10 seconds for up to 10 minutes and marks the domain verified.
- **Sending records**: once the service has DKIM tokens for the domain, a second button adds the SES DKIM records. With Resend, it adds the DKIM, SPF and bounce records.
- **DMARC**: a separate, recommended button on verified domains. FayMail looks first and offers it only when neither the domain nor its parent has a DMARC record.
- **Incoming mail (MX)**: only on verified domains, and as its own step with a warning, because it moves the domain's mail away from its old provider. Old MX records must be removed at the provider.
- The records always stay listed under **Or add them yourself**.

The return from the provider only brings the person back. FayMail checks DNS itself and ignores what the provider's redirect says.

## Setting it up

You need a domain you control to act as your provider id, for example `example.com`. It appears in every template and in the name of your public key's DNS record.

1. Make a 2048-bit RSA key, readable only by the FayMail user:

   ```sh
   openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out .local/domain-connect.pem
   chmod 600 .local/domain-connect.pem
   ```

2. Set these in `.env`. `FAY_PUBLIC_URL` is required, because providers send people back to it:

   ```sh
   FAY_DOMAIN_CONNECT_ID=example.com
   FAY_DOMAIN_CONNECT_KEY_FILE=/path/to/.local/domain-connect.pem
   # FAY_DOMAIN_CONNECT_KEY_HOST=_dck1
   ```

3. Print what to publish, without sending it anywhere:

   ```sh
   faymail domain-connect key        # TXT records for _dck1.example.com
   faymail domain-connect templates  # five template files
   ```

4. Publish the key's TXT records at `_dck1.<your id>`. Submit the templates to the [Domain-Connect/Templates](https://github.com/Domain-Connect/Templates) repository and follow each provider's onboarding. Some providers review templates by hand, which can take weeks.

Until a provider has your templates, its customers see the records to copy. To rotate the key, publish a new key under a second name, set `FAY_DOMAIN_CONNECT_KEY_HOST` to it with the new key file, and remove the old record once the change is live.

## The templates

| Service | Records | Offered |
|---|---|---|
| `verify` | TXT `_faymail` | Until the domain is verified |
| `send-ses` | Three DKIM CNAMEs | While SES sending records are missing |
| `send-resend` | DKIM TXT, MX and SPF on the send subdomain (SPF merged with any existing record) | While Resend sending records are missing |
| `dmarc` | TXT `_dmarc` with `v=DMARC1; p=none` | On verified domains, only while DNS has no DMARC record |
| `receive` | MX for the domain | On verified domains, as a separate step |

Every link is signed with your key, so a provider refuses a link anyone has altered. No template touches the domain's A, AAAA, `www` or other TXT records.

## Limits and safety

- The provider host comes from the domain's `_domainconnect` TXT record, which its owner controls. FayMail contacts it only over HTTPS on public addresses, with 5-second timeouts and replies of at most 64 KB.
- A provider's answer is kept for a day. Each account can make 10 new lookups an hour.
- The provider must answer at the domain itself. A subdomain such as `mail.example.com` whose zone is `example.com` gets the records to copy.
- The return link is signed, expires after 30 minutes and leads only to that account's Domains page.
