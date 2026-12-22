// "Copy for AI": a prompt a business owner can paste into an assistant to get
// help, or a developer's assistant can use to set FayMail up. It names the
// account's own domains and records and never contains a key or secret.

/** The DNS records one domain needs, as [type, name, value, purpose]. */
export function records(domain, access) {
  const list = [];
  if (!domain.verified_at) list.push(["TXT", "_faymail." + domain.domain, domain.challenge, "proves the account owns the domain"]);
  if (access?.mx) list.push(["MX", domain.domain, `10 ${access.mx}.`, "delivers incoming mail to this server"]);
  // Platform sending signs mail with Amazon SES Easy DKIM.
  for (const token of domain.ses_dkim ?? [])
    list.push(["CNAME", `${token}._domainkey.${domain.domain}`, `${token}.dkim.amazonses.com`, "lets this service sign mail from the domain (DKIM)"]);
  // Or with Resend: a DKIM key, plus SPF and bounce handling on a subdomain.
  for (const r of domain.resend_records ?? [])
    list.push([r.type, r.name, r.type === "MX" ? `${r.priority ?? 10} ${r.value}` : r.value,
      /\._domainkey(\.|$)/.test(r.name) ? "lets this service sign mail from the domain (DKIM)" : "lets this service send from the domain and handle bounces (SPF)"]);
  return list;
}

export function prompt(d) {
  const access = d.access ?? {};
  const base = access.public_url || location.origin;
  const product = access.name || "FayMail";
  const lines = [
    `I use ${product}, an email service for my own domain. Help me with it. My account is "${d.tenant.name}".`,
    "",
    "I am not technical. Explain each step in plain words, one step at a time. For DNS records, first ask me which company manages my domain's DNS (for example GoDaddy, Namecheap, Cloudflare or Google), then give me click-by-click instructions for that company's website. The technical details below are for you, or for a developer who helps me.",
    "",
    "## Server",
    `- API base URL: ${base}/v1 (send keys as "Authorization: Bearer <key>")`,
    `- MCP server for AI assistants: ${base}/mcp (streamable HTTP, same key as a Bearer token). Desktop apps can run: FAYMAIL_KEY=<key> faymail mcp --url ${base}`,
    "- API reference: https://github.com/Hanzla-Double3/faymail/blob/main/openapi.yaml",
    "",
    "## My domains",
  ];
  if (!d.domains.length) lines.push("- None yet. First step: add a domain (POST /v1/admin/domains {\"domain\":\"example.com\"}).");
  for (const x of d.domains) {
    lines.push(`- ${x.domain}: ${x.verified_at ? "verified" : "waiting for DNS"}`);
    for (const [type, name, value, why] of records(x, access)) lines.push(`  - ${type} record, name ${name}, value ${value} (${why})`);
  }
  if (d.domains.length) lines.push("  The email provider used for sending (Resend or Amazon SES) gives its own SPF and DKIM records to add as well.");
  const boxes = d.mailboxes ?? [];
  lines.push("", "## My addresses");
  if (!boxes.length) lines.push("- None yet.");
  for (const m of boxes) lines.push(`- ${m.address}${m.receives === false ? " (send only: sends codes and notifications, receives nothing)" : ""}${m.active ? "" : " (disabled)"}`);
  lines.push("", `Sending is ${d.relay ? `set up through ${d.relay.provider === "ses" ? "Amazon SES" : "Resend"}` : "not set up yet: an admin connects Resend or Amazon SES on the Sending page"}.`,
    "",
    "## How the API works",
    "- Keys: an admin key manages domains, mailboxes and keys. Each mailbox key opens one address, for reading (mail:read), for sending (mail:send) or for both (mail:read_send).",
    "- Add a domain: POST /v1/admin/domains, add the TXT record, then POST /v1/admin/domains/{domain}/verify.",
    "- Create an address: POST /v1/admin/mailboxes {\"address\":\"hello@example.com\"}. Add \"receives\":false for a send-only address.",
    "- Create a key: POST /v1/admin/keys {\"mailbox_id\":\"...\",\"scope\":\"mail:send\"}. The key is shown once.",
    "- Send: POST /v1/send with a send key and an Idempotency-Key header: {\"to\":[\"someone@example.org\"],\"subject\":\"Hi\",\"text\":\"Hello\"}. Check delivery with GET /v1/send/{id}.",
    "- Read: GET /v1/mail with a read key lists received mail; GET /v1/mail/{id} returns one message.",
    "",
    "I have not included any keys. Ask me to paste one only when a step needs it, and never put keys in code you share.");
  return lines.join("\n");
}
