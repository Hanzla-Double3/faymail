# Security policy

Report a vulnerability privately through **Security → Report a vulnerability** on this repository's GitHub page. Please do not open a public issue for it. Include the version or commit, what an attacker can do and the steps to reproduce it. Use synthetic mail and your own installation.

Fixes go to the latest version on the main branch. There are no supported older releases yet.

Reports about these are especially useful:

- Access to another tenant's or mailbox's data
- Relaying mail or choosing a From address the key does not own
- Script execution in the dashboard through a message
- Requests to private addresses through webhooks or push subscriptions
- Forged provider callbacks
- Leaked keys, provider credentials or message content
