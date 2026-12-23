// "Copy for AI": a prompt a business owner can paste into an assistant to get
// help, or a developer's assistant can use to set FayMail up. It names the
// account's own domains and records and never contains a key or secret.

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
    const own = x.sending_by === "own";
    lines.push(`- ${x.domain}: ${{ verify: "step 1 of 2, not verified yet", records: "step 2 of 2, verified but cannot send until the sending records are found", blocked: "verified, but the service cannot send from it: contact the service" }[x.setup] ?? "verified"}`);
    for (const r of x.records) lines.push(`  - Step ${r.step}, ${{ policy: "recommended", receiving: "needed to receive mail" }[r.use] ?? "required"}: ${r.type} record, name ${r.name}, ${r.priority != null ? `priority ${r.priority}, ` : ""}value ${r.value} (${r.purpose})`);
    if (x.setup === "verify" && x.sending_by === "service") lines.push("  - Step 2 also has sending records (DKIM). They appear on the Domains page seconds after verifying, so copy this text again then.");
    if (x.setup === "records" && !x.records.some((r) => r.use === "sending")) lines.push("  - The sending records are being prepared. Copy this text again in a minute.");
    if (own) lines.push("  - My own sending provider lists the DKIM and SPF records it needs. Those must be added as well.");
    if (x.note) lines.push(`  - ${x.note}.`);
    lines.push(`  - ${x.spf}`);
  }
  if (d.domains.length) lines.push("  Before adding a DMARC record, check whether the domain already has one. There may be only one, and an existing one stays.");
  const boxes = d.mailboxes ?? [];
  lines.push("", "## My addresses");
  if (!boxes.length) lines.push("- None yet.");
  for (const m of boxes) lines.push(`- ${m.address}${m.receives === false ? " (send only: sends codes and notifications, receives nothing)" : ""}${m.active ? "" : " (disabled)"}`);
  lines.push("", `Sending is ${d.relay ? `set up through ${d.relay.provider === "ses" ? "Amazon SES" : "Resend"}` : d.platform_sending ? "done by the service, for each domain whose sending records are found" : "not set up yet: an admin connects Resend or Amazon SES on the Sending page"}.`,
    "",
    "## How the API works",
    "- Keys: an admin key manages domains, mailboxes and keys. Each mailbox key opens one address, for reading (mail:read), for sending (mail:send) or for both (mail:read_send).",
    "- Add a domain: POST /v1/admin/domains, add the TXT record, then POST /v1/admin/domains/{domain}/verify. GET /v1/admin/domains/{domain}/records lists every record with what DNS has now.",
    "- Create an address: POST /v1/admin/mailboxes {\"address\":\"hello@example.com\"}. Add \"receives\":false for a send-only address.",
    "- Create a key: POST /v1/admin/keys {\"mailbox_id\":\"...\",\"scope\":\"mail:send\"}. The key is shown once.",
    "- Send: POST /v1/send with a send key and an Idempotency-Key header: {\"to\":[\"someone@example.org\"],\"subject\":\"Hi\",\"text\":\"Hello\"}. Check delivery with GET /v1/send/{id}.",
    "- Read: GET /v1/mail with a read key lists received mail; GET /v1/mail/{id} returns one message.",
    "",
    "I have not included any keys. Ask me to paste one only when a step needs it, and never put keys in code you share.");
  return lines.join("\n");
}
