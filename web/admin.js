// Tenant administration. Every page reads one overview and reloads after changes.
import {
  ApiError, badge, button, bytes, cancelSend, confirm, copyButton, delivery, field, form, h, on, page, reason, request, scheduled, secret, section, seen, sendStatus, status, table, toast, when,
} from "./ui.js";
import { prompt, records } from "./assist.js";
import { providerName, providerSection, relayStatus, reportsSection, serverCard } from "./providers.js";
import { importPage, importSection } from "./imports.js";
import { forwarding, forwardSection } from "./forwarding.js";

const MB = 1048576;
const live = (k) => !k.revoked_at && (!k.expires_at || new Date(k.expires_at) > new Date());
const access = (k) => k.scope === "admin" ? "Admin" : k.scope === "mail:send" ? "Send" : k.scope === "mail:read_send" ? "Read and send" : k.scope === "mail:reply" ? "Read, replies only" : k.scope === "mail:imap" ? (k.can_send ? "Mail app" : "Mail app, read only") : k.push_register ? "Read and push" : "Read";
const PLANS = { trial: "Trial", free: "Free", custom: "Custom" };
const modes = { off: "Off", push: "Push", webhook: "Webhook" };
/** Keep the exact byte count unless someone edits the rounded number. */
const toMb = (n) => n == null ? "" : String(+(n / MB).toFixed(2));
const toBytes = (text, before) => text === toMb(before) ? before ?? null : text === "" ? null : Math.round(Number(text) * MB);

function context(key, reload) {
  const base = `#/admin/${key.tenant_id}/`;
  const call = (method, path, body) => request(key, method, "admin" + path, body && { body });
  /** Change something, say so, then show the new state. */
  const change = async (done, ...args) => {
    const value = await call(...args);
    toast(done);
    reload();
    return value;
  };
  return { base, call, change };
}
const aliasCount = (d, m) => {
  const n = d.aliases.filter((a) => a.mailbox_id === m.mailbox_id).length;
  return n ? `${n} other address${n > 1 ? "es" : ""}` : "";
};
const addressOf = (data, id) => data.mailboxes.find((m) => m.mailbox_id === id)?.address ?? "Unknown mailbox";

function usage(label, used, limit, show = String) {
  const value = limit > 0 ? Math.min(used / limit, 1) : 1;
  return h("div", { class: "space-y-1.5" },
    h("div", { class: "flex justify-between gap-4" }, h("span", {}, label), h("span", { class: "text-muted tabular-nums" }, `${show(used)} of ${show(limit)}`)),
    h("progress", { class: "meter" + (value >= 0.95 ? " meter-full" : ""), max: "1", value, "aria-label": label }));
}

async function overview(key, _, { reload }) {
  const { base, call } = context(key, reload), d = await call("GET", "");
  const today = new Date().toISOString().slice(0, 10);
  const spent = d.tenant.sent_on === today ? d.tenant.sent_recipients : 0;
  const monthSpent = d.tenant.sent_month === today.slice(0, 8) + "01" ? d.tenant.month_recipients : 0;
  const pending = d.domains.filter((x) => !x.verified_at);
  const held = d.recovery.reduce((n, r) => n + r.messages, 0);
  const plural = (n, one, many = one + "s") => `${n} ${n === 1 ? one : many}`;
  const issues = [
    d.unresolved_sends.length && ["sending", `${plural(d.unresolved_sends.length, "sent message")} with an unknown outcome`, "Check the provider, then settle each one."],
    d.notifications.exhausted && ["notifications", `${plural(d.notifications.exhausted, "notification")} gave up`, "Fix the destination, then replay."],
    held && ["mailboxes", `${plural(held, "message")} held back`, "Raise a limit or enable the mailbox, then release them."],
    d.domains.length && pending.length && ["domains", `${plural(pending.length, "domain")} waiting for DNS`, "Add the TXT record, then verify."],
  ].filter(Boolean);
  const steps = [
    ["domains", "Add and verify a domain", d.domains.some((x) => x.verified_at)],
    ["mailboxes", "Create a mailbox", d.mailboxes.length > 0],
    ["keys", "Issue a mailbox key", d.keys.some((k) => k.mailbox_id)],
    d.sending_managed ? ["sending", "Sending is set up by the service", Boolean(d.relay || d.platform_sending)]
    : ["sending", "Connect Resend or Amazon SES to send mail", Boolean(d.relay)],
  ];
  return { node: page(d.tenant.name,
    steps.some((s) => !s[2]) && assistant(d),
    steps.some((s) => !s[2]) && section("Finish setting up", "Receiving needs the first three. Sending needs all four.",
      h("ol", { class: "divide-y divide-line border-y border-line" }, steps.map(([to, text, done]) => h("li", { class: "flex items-center gap-3 py-2.5" },
        done ? h("span", { class: "flex-1 text-muted" }, text) : h("a", { class: "flex-1 font-medium", href: base + to }, text),
        done ? badge("Done", "good") : badge("To do"))))),
    section("Needs attention", null, issues.length
      ? h("ul", { class: "divide-y divide-line border-y border-line" }, issues.map(([to, text, next]) => h("li", { class: "py-3" },
        h("a", { class: "font-medium", href: base + to }, text), h("p", { class: "text-muted" }, next))))
      : h("p", { class: "text-muted" }, "Nothing right now. Failed notifications, unknown sends and held mail show up here.")),
    d.tenant.plan && plan(d),
    section("Usage", null, h("div", { class: "max-w-md space-y-5" },
      usage("Storage", d.tenant.used_bytes, d.tenant.quota_bytes, bytes),
      usage("Recipients today (UTC)", spent, d.daily_limit ?? d.tenant.daily_recipients),
      d.daily_limit < d.tenant.daily_recipients && h("p", { class: "hint -mt-3" },
        `New accounts start lower. The daily limit rises each week up to ${d.tenant.daily_recipients.toLocaleString()}.`),
      d.tenant.monthly_recipients != null && usage("Recipients this month (UTC)", monthSpent, d.tenant.monthly_recipients),
      d.tenant.max_mailboxes != null && usage("Mailboxes", d.mailboxes.filter((m) => m.receives).length, d.tenant.max_mailboxes),
      d.tenant.max_send_only != null && usage("Send-only addresses", d.mailboxes.filter((m) => !m.receives).length, d.tenant.max_send_only),
      d.tenant.max_domains != null && usage("Domains", d.domains.length, d.tenant.max_domains)),
    !d.tenant.plan && !d.sending_managed && h("details", { class: "max-w-md" }, h("summary", { class: "text-accent" }, "Change storage limit"),
      h("div", { class: "pt-4" }, form({ action: "Save limit",
        fields: [field({ label: "Storage limit in MB", name: "mb", type: "number", min: "0.01", step: "any", required: true, value: toMb(d.tenant.quota_bytes) })],
        save: async ({ mb }) => {
          await call("PUT", "/quota", { quota_bytes: toBytes(mb, d.tenant.quota_bytes) });
          toast("Storage limit saved");
          reload();
        } })))),
  ) };
}

/** Hosted accounts: what the plan is and when the trial ends. */
function plan(d) {
  const t = d.tenant;
  const left = t.trial_ends_at && Math.max(0, Math.ceil((new Date(t.trial_ends_at) - new Date()) / 86400000));
  return section("Plan", null, h("div", { class: "notice max-w-md space-y-1" },
    h("div", { class: "flex items-center gap-2" }, h("h3", {}, PLANS[t.plan] ?? t.plan), t.suspended_at && badge("Suspended", "bad"), !t.suspended_at && t.paused_at && badge("Paused", "warn")),
    t.plan === "trial" && (left > 0
      ? h("p", {}, `${left === 1 ? "1 day" : left + " days"} left. The trial ends on `, on(t.trial_ends_at), ".")
      : h("p", {}, "The trial ended on ", on(t.trial_ends_at), ".")),
    h("p", { class: "text-muted" }, t.paused_at ? "Upgrade to send mail and make changes again." : "The service sets this account's limits. Ask it for more room.")));
}

/** Copies a prompt for an AI assistant. It holds no keys. */
function assistant(d) {
  return h("div", { class: "notice mb-8 flex max-w-2xl flex-wrap items-center gap-x-4 gap-y-3" },
    h("p", { class: "min-w-0 flex-1" }, h("span", { class: "block font-medium" }, "Get help from an AI assistant"),
      h("span", { class: "text-muted" }, "Copies your domains, the DNS records to add and short API notes, to paste into ChatGPT, Claude or another assistant. No keys are included.")),
    copyButton(prompt(d), "Copy for AI"));
}

/** Platform sending per domain, from the SES identity's or the Resend domain's state. */
const SENDING = { creating: ["Sending: setting up", "warn"], pending: ["Sending: waiting for DNS", "warn"], failed: ["Sending: records not found", "warn"],
  verified: ["Can send", "good"], conflict: ["Cannot send", "bad"], refused: ["Sending: on hold", "warn"] };
const sendingOf = (x) => x.resend_state ?? x.ses_state;

async function domains(key, [kind, back], { reload }) {
  const { base, call, change } = context(key, reload), d = await call("GET", "");
  const returned = kind === "connected" && back ? decodeURIComponent(back) : null;
  const record = ([type, name, value, why]) => h("div", { "data-inbound": String(type === "MX" && value === `10 ${d.access?.mx}.`), class: "grid gap-x-3 gap-y-1 border-t border-line pt-2 first:border-0 first:pt-0 sm:grid-cols-[3rem_1fr]" },
    h("span", { class: "font-medium" }, type),
    h("div", { class: "min-w-0 space-y-1" },
      h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1" }, h("span", { class: "w-12 text-muted" }, "Name"), h("span", { class: "code min-w-0 flex-1" }, name), copyButton(name)),
      h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1" }, h("span", { class: "w-12 text-muted" }, "Value"), h("span", { class: "code min-w-0 flex-1" }, value), copyButton(value)),
      h("p", { class: "hint" }, why[0].toUpperCase() + why.slice(1) + ".")));
  return { node: page("Domains",
    assistant(d),
    section("Your domains", "Mailboxes can only use a domain you have proved you own.",
      d.domains.length ? h("ul", { class: "divide-y divide-line border-y border-line" }, d.domains.map((x) => h("li", { class: "space-y-3 py-4" },
        h("div", { class: "flex flex-wrap items-center gap-3" }, h("h3", { class: "break-all" }, x.domain), x.verified_at ? badge("Verified", "good") : badge("Waiting for DNS", "warn"),
          SENDING[sendingOf(x)] && badge(...SENDING[sendingOf(x)]),
          !x.verified_at && h("span", { class: "ml-auto" }, button("Verify", () => change("Domain verified", "POST", `/domains/${x.domain}/verify`)))),
        connectSlot(x, d, { call, returned }),
        records(x, d.access).length > 0 && h("div", { class: "space-y-3", "data-records": x.domain },
          h("p", { class: "text-muted" }, !x.verified_at ? "Add these records at your DNS provider, then verify."
            : ["pending", "failed"].includes(sendingOf(x)) ? `Add the ${x.resend_records ? "sending" : "DKIM"} records below at your DNS provider.`
            : records(x, d.access).length > 1 ? "Keep these records at your DNS provider." : "Keep this record at your DNS provider."),
          records(x, d.access).map(record)),
        ["creating", "pending"].includes(sendingOf(x)) && h("p", { class: "hint" }, x.resend_records || sendingOf(x) === "creating"
          ? "Sending starts once the records are found. This is checked every minute." : "Sending starts once the DKIM records are found. This is checked every few minutes."),
        sendingOf(x) === "failed" && h("p", { class: "hint" }, "The records were not found yet. Check them at your DNS provider; this is checked again every few minutes."),
        sendingOf(x) === "refused" && h("p", { class: "hint" }, "This service cannot add more sending domains right now. Its operator has been told, and sending from this domain starts once they make room. Receiving mail is not affected."),
        sendingOf(x) === "conflict" && h("p", { class: "hint" }, "This domain is already set up for sending elsewhere on this service, so it cannot send from here. Contact the service."),
        x.verified_at && catchAll(x, d, { base, change }))))
        : h("p", { class: "text-muted" }, "No domains yet. Add the first one below.")),
    section("Add a domain", null, form({ action: "Add domain",
      fields: [field({ label: "Domain", name: "domain", required: true, placeholder: "example.com", autocomplete: "off", spellcheck: "false" })],
      save: ({ domain }) => change("Domain added", "POST", "/domains", { domain: domain.trim() }) }))) };
}

/** Mail to any unknown address at a domain goes to one mailbox. Off unless turned on. */
function catchAll(x, d, { base, change }) {
  const path = `/domains/${encodeURIComponent(x.domain)}/catch-all`;
  const wrap = (...children) => h("div", { "data-catch-all": x.domain, class: "max-w-2xl space-y-3 border-t border-line pt-4" },
    h("h4", { class: "font-medium" }, "Catch-all"), ...children);
  if (x.catch_all) return wrap(
    h("p", { class: "flex flex-wrap items-center gap-2" }, badge("On", "warn"),
      h("span", { class: "min-w-0 wrap-anywhere" }, "Mail to any other address at ", h("strong", {}, x.domain), " goes to ",
        h("a", { href: `${base}mailboxes/${x.catch_all}` }, addressOf(d, x.catch_all)), ".")),
    button("Turn off catch-all", () => change("Catch-all turned off", "PUT", path, { mailbox_id: null })));
  const boxes = d.mailboxes.filter((m) => m.receives && m.active && m.domain === x.domain)
    .concat(d.mailboxes.filter((m) => m.receives && m.active && m.domain !== x.domain));
  const intro = h("p", { class: "text-muted" }, `Off. Mail to addresses at ${x.domain} that have no mailbox or alias is refused.`);
  if (!boxes.length) return wrap(intro);
  return wrap(intro, h("details", { class: "space-y-3" }, h("summary", { class: "text-accent" }, "Turn on catch-all"),
    h("p", { class: "notice notice-warn" }, "Most mail to made-up addresses is spam, and a catch-all lets all of it in. Prefer aliases for the addresses you use. Send-only and disabled addresses still refuse mail."),
    form({ action: "Turn on catch-all",
      fields: [field({ label: "Deliver to", name: "mailbox", options: boxes.map((m) => [m.mailbox_id, m.address]) })],
      save: ({ mailbox }) => change("Catch-all turned on", "PUT", path, { mailbox_id: mailbox }) })));
}

/**
 * Domain Connect: when the domain's DNS provider has this service's templates,
 * one signed link adds the records there. The records stay listed below.
 */
function connectSlot(x, d, { call, returned }) {
  const slot = h("div", { class: "space-y-3 empty:hidden" });
  const sendingPending = ["creating", "pending", "failed"].includes(sendingOf(x));
  if (!x.verified_at || sendingPending || (x.verified_at && d.access?.mx) || returned === x.domain) {
    call("GET", `/domains/${encodeURIComponent(x.domain)}/connect`).then((c) => fill(c), () => fill(null));
  }
  const go = (href, label) => h("a", { class: "btn btn-primary", href, rel: "noopener noreferrer" }, label);
  function fill(c) {
    const at = c?.provider;
    const records = slot.parentElement?.querySelector(`[data-records="${CSS.escape(x.domain)}"]`);
    const setup = c?.links.verify ?? c?.links.send;
    if (returned === x.domain) slot.append(checking(at));
    else if (setup) {
      slot.append(h("div", { class: "notice max-w-2xl space-y-3" },
        h("p", {}, "Your DNS is at ", h("strong", {}, at), ". ", h("strong", {}, `Set up at ${at}`),
          ` adds the ${c.links.verify ? "" : "sending "}records below for you. You sign in at ${at} and see each record before anything changes.`),
        go(setup, `Set up at ${at}`)));
      // The records stay one click away.
      if (records) {
        const folded = h("details", { class: "space-y-3" }, h("summary", { class: "text-accent" }, "Or add them yourself"));
        records.before(folded);
        folded.append(records);
      }
    }
    if (c?.links.receive && returned !== x.domain) {
      // The inbound MX is this step's record, not one of the records to add.
      const inbound = records?.querySelectorAll('[data-inbound="true"]') ?? [];
      inbound.forEach((row) => row.remove());
      if (records && inbound.length && !records.querySelector("[data-inbound]")) records.remove();
      slot.parentElement.insertBefore(moveStep(c, at), slot.parentElement.querySelector("[data-catch-all]"));
    }
  }
  const moveStep = (c, at) => h("div", { class: "max-w-2xl space-y-3 border-t border-line pt-4" },
    h("h4", { class: "font-medium" }, "Move incoming mail to FayMail"),
    h("p", { class: "text-muted" }, `This changes where mail for ${x.domain} is delivered (its MX record). From then on mail stops arriving at your old provider. Do this after your old mail is imported.`),
    h("p", { class: "notice notice-warn" }, `Your old provider keeps the mail it already has, but new mail goes only here. At ${at}, remove any other MX records for the domain.`),
    go(c.links.receive, `Move mail at ${at}`));
  /** Back from the provider: check DNS here for up to 10 minutes. */
  function checking(at) {
    const note = h("p", {}, at ? `Checking the records ${at} added…` : "Checking the records…");
    const box = h("div", { class: "notice max-w-2xl", role: "status" }, note);
    requestAnimationFrame(() => box.scrollIntoView({ block: "center" }));
    if (x.verified_at) {
      note.textContent = sendingPending ? "Sending starts once the records are found. This is checked every minute." : "The records are in place.";
      return box;
    }
    const until = Date.now() + 10 * 60 * 1000;
    const tick = async () => {
      if (!box.isConnected) return;
      try {
        await call("POST", `/domains/${encodeURIComponent(x.domain)}/verify`);
        toast("Domain verified");
        location.hash = location.hash.replace(/\/connected\/.*$/, "");
        return;
      } catch (e) {
        if (e.status !== 409 && e.status !== 503) throw e;
      }
      if (Date.now() < until) return setTimeout(tick, 10000);
      box.className = "notice notice-warn max-w-2xl";
      note.textContent = `The records have not shown up after 10 minutes. Check them${at ? ` at ${at}` : ""}, or add them yourself below.`;
    };
    setTimeout(tick, 1500);
    return box;
  }
  return slot;
}

async function mailboxes(key, [id, sub, importId], { reload, signIn }) {
  const { base, call, change } = context(key, reload), d = await call("GET", "");
  const box = id && d.mailboxes.find((m) => m.mailbox_id === id);
  const imports = box?.receives && d.access?.imports;
  if (box && sub === "import" && imports) return importPage(key, box, { base, call }, importId);
  if (box) return mailbox(key, box, d, { base, call, change, signIn }, imports && await importSection(box, { base, call }).catch(() => null),
    box.receives && await forwarding(box, { call }).catch(() => null));
  const verified = d.domains.filter((x) => x.verified_at);
  const held = new Map(d.recovery.map((r) => [r.mailbox_id, r.messages]));
  const storage = field({ label: "Storage limit in MB (optional)", name: "mb", type: "number", min: "0.01", step: "any", hint: "Leave empty to share the tenant limit." });
  const kind = (value, title, text) => h("label", { class: "flex items-start gap-3" },
    h("input", { type: "radio", name: "kind", value, checked: value === "full", class: "mt-1 shrink-0", onchange: () => { storage.hidden = value === "send"; } }),
    h("span", {}, h("span", { class: "block font-medium" }, title), h("span", { class: "text-muted" }, text)));
  const kindChoice = () => h("fieldset", { class: "space-y-3" }, h("legend", { class: "mb-1.5 font-medium" }, "Type"),
    kind("full", "Mailbox", "Receives and sends mail. People and mail apps can use it."),
    kind("send", "Send only", "For codes, reports and notifications from your apps. Mail sent to it is refused and it uses no storage."));
  return { node: page("Mailboxes",
    section("All mailboxes", null, table(["Address", "Status", "Storage", "Notifications"], d.mailboxes.map((m) => [
      h("a", { class: "font-medium", href: `${base}mailboxes/${m.mailbox_id}` }, m.address),
      h("div", { class: "flex flex-wrap gap-1.5" }, m.active ? badge("Active", "good") : badge("Disabled"), !m.receives && badge("Send only"),
        aliasCount(d, m) && badge(aliasCount(d, m)), d.domains.some((x) => x.catch_all === m.mailbox_id) && badge("Catch-all"),
        held.has(m.mailbox_id) && badge(`${held.get(m.mailbox_id)} held`, "warn")),
      m.receives ? bytes(m.used_bytes) + (m.quota_bytes ? " of " + bytes(m.quota_bytes) : "") : "None",
      m.receives ? modes[m.notify_mode] : "None"]),
    "No mailboxes yet.")),
    section("Create a mailbox", null, verified.length
      ? form({ action: "Create mailbox",
        fields: [field({ label: "Address", name: "address", required: true, placeholder: "hello@" + verified[0].domain, autocomplete: "off", spellcheck: "false",
          hint: "Verified domains: " + verified.map((x) => x.domain).join(", ") + ". New addresses start receiving mail when the server next updates its recipient list, usually within two minutes." }),
        kindChoice(),
        storage],
        save: ({ address, mb, kind }) => change("Mailbox created", "POST", "/mailboxes", kind === "send"
          ? { address: address.trim(), receives: false } : { address: address.trim(), quota_bytes: toBytes(mb) }) })
      : h("p", { class: "text-muted" }, "First ", h("a", { href: base + "domains" }, "add and verify a domain"), "."))) };
}

function mailbox(key, box, d, { base, call, change, signIn }, imported, forwards) {
  const path = "/mailboxes/" + box.mailbox_id;
  const held = d.recovery.find((r) => r.mailbox_id === box.mailbox_id);
  const hook = d.webhooks.find((w) => w.mailbox_id === box.mailbox_id);
  const devices = d.subscriptions.filter((s) => s.mailbox_id === box.mailbox_id);
  const settings = (active, quota, imap) => ["PUT", path, { active, quota_bytes: quota, ...(imap != null && { imap }) }];

  const url = field({ label: "Webhook URL", name: "url", type: "url", placeholder: "https://example.com/hooks/mail", value: hook?.url ?? "",
    hint: "A public https:// address. FayMail signs every event with a secret shown once. A new URL gets a new secret." });
  const shown = h("div", {});
  const choice = (value, title, text) => h("label", { class: "flex items-start gap-3" },
    h("input", { type: "radio", name: "mode", value, checked: box.notify_mode === value, class: "mt-1 shrink-0", onchange: () => { url.hidden = value !== "webhook"; } }),
    h("span", {}, h("span", { class: "block font-medium" }, title), h("span", { class: "text-muted" }, text)));
  url.hidden = box.notify_mode !== "webhook";
  const saveNotify = async (body) => {
    const saved = await call("PUT", path + "/notifications", body);
    box.notify_mode = saved.mode;
    toast("Notification settings saved");
    shown.replaceChildren(saved.signing_secret ? secret({ title: "Webhook signing secret", value: saved.signing_secret,
      text: "Store this in your receiver now. It is not shown again. Any earlier secret has stopped working." }) : "");
  };

  const keys = section("Keys", box.receives ? "Each key opens this mailbox only. Reading and sending use separate keys." : "Send keys for this address. It has no mail to read.",
    keyTable(d.keys.filter((k) => k.mailbox_id === box.mailbox_id && live(k)), null, { change, data: d }), h("h3", { class: "pt-2" }, "Create a key"), issueForm([box], call, signIn));
  const toggle = box.active
    ? section("Disable this " + (box.receives ? "mailbox" : "address"), box.receives ? "Its keys stop working. New mail is held until you enable it again." : "Its keys stop working until you enable it again.",
      button(box.receives ? "Disable mailbox" : "Disable address", async () => {
        if (await confirm({ title: `Disable ${box.address}?`, text: "Its keys stop working at once and queued messages will not be sent. You can enable it again later.", action: "Disable", danger: true }))
          await change("Disabled", ...settings(false, box.quota_bytes));
      }, "btn-danger"))
    : section("This " + (box.receives ? "mailbox" : "address") + " is disabled", box.receives ? "Its keys do not work, and new mail is held." : "Its keys do not work.",
      button("Enable", () => change("Enabled", ...settings(true, box.quota_bytes)), "btn-primary"));
  if (!box.receives) return { node: page(box.address, h("p", { class: "-mt-5 mb-7" }, h("a", { href: base + "mailboxes" }, "All mailboxes")),
    h("p", { class: "notice mb-8 max-w-2xl" }, "Send only. Use it for sign-in codes, reports and notifications from your apps. Mail sent to this address is refused, so set a Reply-To if people should be able to answer."),
    keys, opensSection(box, path, change, d.access), toggle) };

  return { node: page(box.address, h("p", { class: "-mt-5 mb-7" }, h("a", { href: base + "mailboxes" }, "All mailboxes")),
    held && h("div", { class: "notice notice-warn mb-8 flex flex-wrap items-center gap-3" },
      h("p", { class: "flex-1" }, `${held.messages} held (${bytes(held.bytes)}). They arrived while the mailbox was disabled or over its limit.`),
      button("Release held mail", async () => {
        const r = await change("Release finished", "POST", path + "/recover");
        toast(r.remaining ? `${r.released} released, ${r.remaining} still held. Check the limits.` : `${r.released} released`);
      })),
    aliasSection(box, d, { base, change }),
    forwards && forwardSection(box, forwards, { change }),
    section("Notifications", "Tell an app or device that new mail arrived. Events contain identifiers only, never mail content.",
      form({ action: "Save notifications", fields: [h("fieldset", { class: "space-y-3" }, h("legend", { class: "sr-only" }, "How to notify"),
        choice("off", "Off", "Clients check for new mail themselves."),
        choice("webhook", "Webhook", "FayMail calls your server once per message."),
        choice("push", "Push", `Registered browsers get a notice. ${devices.length} registered now.`)), url],
      extra: hook && button("Replace signing secret", async () => {
        if (await confirm({ title: "Replace the signing secret?", text: "Your receiver will reject events until it uses the new secret.", action: "Replace secret" }))
          await saveNotify({ mode: "webhook", url: hook.url, rotate_secret: true });
      }),
      save: ({ mode, url }) => saveNotify(mode === "webhook" ? { mode, url: url.trim() } : { mode }) }), shown),
    keys,
    sentSection(box, path, change),
    opensSection(box, path, change, d.access),
    d.access?.imap && imapSection(box, d, { call, change, settings }),
    imported,
    section("Storage", null, form({ action: "Save limit",
      fields: [field({ label: "Storage limit in MB", name: "mb", type: "number", min: "0.01", step: "any", value: toMb(box.quota_bytes),
        hint: `Using ${bytes(box.used_bytes)}. Leave empty to share the tenant limit.` })],
      save: ({ mb }) => change("Storage limit saved", ...settings(box.active, toBytes(mb, box.quota_bytes))) })),
    toggle) };
}

/** Other addresses that deliver here. They count toward no limit. */
function aliasSection(box, d, { base, change }) {
  const mine = d.aliases.filter((a) => a.mailbox_id === box.mailbox_id);
  const verified = d.domains.filter((x) => x.verified_at);
  const caught = verified.filter((x) => x.catch_all === box.mailbox_id);
  return section("Other addresses", "Mail to these addresses arrives in this mailbox. They do not count as mailboxes.",
    mine.length > 0 && h("ul", { class: "max-w-2xl divide-y divide-line border-y border-line" }, mine.map((a) => h("li", { class: "flex flex-wrap items-center gap-3 py-2.5" },
      h("span", { class: "min-w-0 flex-1 wrap-anywhere" }, a.address),
      button("Remove", async () => {
        if (await confirm({ title: `Remove ${a.address}?`, text: "Mail to this address will be refused. Mail that already arrived stays in the mailbox.", action: "Remove", danger: true }))
          await change("Address removed", "DELETE", "/aliases/" + a.alias_id);
      })))),
    caught.length > 0 && h("p", { class: "notice max-w-2xl" }, "Also gets mail for any unknown address at ", caught.map((x, i) => [i ? ", " : "", h("strong", { class: "wrap-anywhere" }, x.domain)]),
      ". ", h("a", { href: base + "domains" }, "Change the catch-all"), "."),
    form({ action: "Add address",
      fields: [field({ label: "Address", name: "address", required: true, placeholder: "info@" + box.domain, autocomplete: "off", spellcheck: "false",
        hint: "On any verified domain: " + verified.map((x) => x.domain).join(", ") + ". It starts receiving within about two minutes." })],
      save: ({ address }) => change("Address added", "POST", "/aliases", { address: address.trim(), mailbox_id: box.mailbox_id }) }));
}

/** Copies of API sends in the Sent folder. Mail apps save their own. */
function sentSection(box, path, change) {
  const keep = (on) => change(on ? "Copies are kept in Sent" : "Copies are no longer kept", "PUT", path,
    { active: box.active, quota_bytes: box.quota_bytes, keep_sent: on });
  return box.keep_sent
    ? section("Sent folder", "A copy of each message the API sends from this address goes to its Sent folder, where the inbox and mail apps show it. Copies count toward storage and are skipped when it is full.",
      button("Stop keeping copies", () => keep(false)))
    : section("Sent folder", "Messages the API sends from this address are not copied to its Sent folder. Mail apps keep their own copies either way.",
      button("Keep copies in Sent", () => keep(true)));
}

const OPENS_GUIDE = "https://github.com/Hanzla-Double3/faymail/blob/main/docs/open-tracking.md";

/** A 1×1 image in HTML API sends shows when a message was opened. Off unless the admin turns it on. */
function opensSection(box, path, change, access) {
  const title = "Open tracking";
  const set = (on) => change(on ? "Open tracking turned on" : "Open tracking turned off", "PUT", path,
    { active: box.active, quota_bytes: box.quota_bytes, track_opens: on });
  const privacy = h("p", { class: "hint max-w-xl" }, "FayMail keeps only when a message was first and last opened and how often. No IP address, device or location. Nothing goes to a third party.");
  if (box.track_opens) return section(title, "HTML mail sent with the API from this address carries a tiny invisible image, so the Sending page can show when it was opened. Mail from mail apps, text-only mail and mail between this account's own mailboxes is never tracked, and a send can turn it off for itself.",
    h("p", { class: "flex flex-wrap items-center gap-2" }, badge("On", "good"), h("span", { class: "text-muted" }, "Tell your recipients you do this, for example in your privacy notice.")),
    button("Turn off open tracking", () => set(false)), privacy);
  if (!access?.public_url) return section(title, "Open tracking needs the server's public address, so recipients' mail apps can load the image. Ask whoever runs this server to set it.");
  return section(title, "Adds a tiny invisible image to HTML mail sent with the API from this address, so you can see when it was opened. Off by default. Tell your recipients you do this, for example in your privacy notice.",
    button("Turn on open tracking", () => set(true), "btn-primary"), privacy);
}

/** One line of the recent sends table. */
const opened = (s) => !s.track_opens ? h("span", { class: "text-muted" }, "Not tracked")
  : s.opened_at ? h("span", { class: "inline-flex flex-wrap items-center gap-x-2" }, when(s.opened_at), s.opens > 1 && h("span", { class: "text-muted" }, `${s.opens} times`))
  : h("span", { class: "text-muted" }, "Not yet");
const sendRow = (base) => (s) => [
  h("a", { class: "font-medium break-words", href: `${base}sending/${s.id}` }, s.subject ?? "(Subject removed)"),
  h("span", { class: "break-all" }, s.from), String(s.recipients), sendStatus(s), opened(s), when(s.status === "cancelled" ? s.created_at : s.send_at ?? s.created_at)];

/** The account's newest sends, 25 at a time. */
function recentSends(first, base, call) {
  const heads = ["Subject", "From", "Recipients", "Status", "Opened", "When"];
  const body = h("div", {}, table(heads, first.sends.map(sendRow(base)), "Nothing sent yet."));
  const more = h("div", {});
  const add = (pageOf) => {
    if (!pageOf.has_more) return more.replaceChildren();
    more.replaceChildren(button("Show older", async () => {
      const next = await call("GET", "/sends?before=" + pageOf.sends.at(-1).id);
      body.append(table(heads, next.sends.map(sendRow(base))));
      add(next);
    }));
  };
  add(first);
  return section("Recent sends", "Every message this account sent, newest first. Subjects are removed once a message is delivered, has failed or was cancelled.", body, more);
}

/** One send: delivery per recipient and, when tracked, when the message was opened. */
function sendPage(base, s, { call, reload }) {
  const back = h("p", { class: "-mt-5 mb-7" }, h("a", { href: base + "sending" }, "Back to sending"));
  const facts = h("p", { class: "text-muted" }, ...(scheduled(s) ? [`From ${s.from}, to be sent `, when(s.send_at, true)] : s.status === "cancelled" ? [`From ${s.from}, cancelled `, when(s.updated_at, true)]
    : [`Sent from ${s.from}, `, when(s.send_at ?? s.created_at, true)]), ". ", sendStatus(s));
  const stop = s.status === "queued" && button("Cancel message", async () => {
    if (await cancelSend(() => call("POST", `/sends/${s.id}/cancel`))) reload();
  });
  const tracked = s.track_opens
    ? section("Opens", null,
      s.opened_at ? h("dl", { class: "max-w-xl divide-y divide-line border-y border-line" },
        h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1 py-2" }, h("dt", { class: "w-32 text-muted" }, "First opened"),
          h("dd", { class: "flex flex-wrap items-center gap-2" }, when(s.opened_at, true), s.open_possibly_automatic && badge("Possibly automatic", "warn"))),
        h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1 py-2" }, h("dt", { class: "w-32 text-muted" }, "Last opened"), h("dd", {}, when(s.last_opened_at, true))),
        h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1 py-2" }, h("dt", { class: "w-32 text-muted" }, "Times opened"), h("dd", { class: "tabular-nums" }, s.opens >= 1000 ? "1,000 or more" : String(s.opens))))
      : h("p", {}, "Not opened yet, or the recipient's mail app does not load images."),
      h("p", { class: "hint max-w-xl" }, s.recipients.length > 1 ? "This is one message, so an open by any recipient counts. " : "",
        "Opens are approximate. \"Possibly automatic\" means the image loaded within 30 seconds of delivery, as Apple Mail and some security scanners do. ",
        h("a", { href: OPENS_GUIDE, target: "_blank", rel: "noopener" }, "How open tracking works")))
    : section("Opens", "Open tracking was off for this message.");
  return { node: page(s.subject ?? "Sent message", back,
    h("div", { class: "mb-8 space-y-4" }, facts, stop),
    !scheduled(s) && s.status !== "cancelled" && tracked,
    section("Recipients", null, table(["Recipient", "Type", "Delivery", "Updated"], s.recipients.map((r) => [
      h("span", { class: "break-all" }, r.address), r.type.toUpperCase(), delivery(s, r),
      r.updated_at ? when(r.updated_at) : "–"])))) };
}

/** Mail apps sign in with the address and a password made for mail apps only. */
function imapSection(box, d, { call, change, settings }) {
  const server = d.access.imap;
  const smtp = server.smtp || {};
  const shown = h("div", {});
  const row = (label, value, copy) => h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1 py-2" },
    h("dt", { class: "w-28 text-muted" }, label), h("dd", { class: "code min-w-0 flex-1" }, value), copy && copyButton(value));
  const list = (...rows) => h("dl", { class: "max-w-xl divide-y divide-line border-y border-line" }, ...rows);
  if (!box.imap) return section("Mail apps", "Let apps such as Outlook, Apple Mail or Thunderbird, and phones, read and send mail for this mailbox. The API keeps working.",
    button("Turn on mail apps", () => change("Mail apps turned on", ...settings(box.active, box.quota_bytes, true)), "btn-primary"));
  const security = (tls) => tls ? "SSL/TLS" : "None. Loopback only";
  const outgoing = smtp.tls_port ? [row("Port", String(smtp.tls_port)), row("Security", security(server.tls)),
    ...(smtp.starttls_port && server.tls ? [row("Or", `Port ${smtp.starttls_port} with STARTTLS`)] : [])]
    : smtp.starttls_port ? [row("Port", String(smtp.starttls_port)), row("Security", server.tls ? "STARTTLS" : security(false))] : null;
  const create = (canSend) => async () => {
    const key = await call("POST", "/keys", { mailbox_id: box.mailbox_id, scope: "mail:imap", can_send: canSend });
    shown.replaceChildren(secret({ title: "Mail app password", value: key.token,
      text: canSend
        ? "Enter it as the password for both incoming and outgoing mail in your app now. It is not shown again, and it works only in mail apps for this mailbox."
        : "Enter it as the password in your app now. It is not shown again. It can read this mailbox but not send." }));
  };
  return section("Mail apps", "Apps see the INBOX and its folders. Deleting a message removes it for every app and the API.",
    h("h3", { class: "text-[13px] font-medium" }, "Incoming mail (IMAP)"),
    list(row("Server", server.host, true), row("Port", String(server.port)), row("Security", security(server.tls))),
    outgoing && h("h3", { class: "text-[13px] font-medium" }, "Outgoing mail (SMTP)"),
    outgoing && list(row("Server", server.host, true), ...outgoing),
    list(row("Username", box.address, true), row("Password", "A mail app password from below")),
    h("p", { class: "hint max-w-xl" }, outgoing
      ? "In your app, set deleted messages to be removed at once. Sent mail follows this account's daily limit and suppression list, as it does over the API."
      : "In your app, set deleted messages to be removed at once. This server does not offer sending from mail apps."),
    h("div", { class: "flex flex-wrap gap-2" },
      button("Create password", create(true), "btn-primary"),
      button("Create read-only password", create(false)),
      button("Turn off mail apps", async () => {
        if (await confirm({ title: "Turn off mail apps?", text: "Apps are disconnected within a minute. Their passwords stay, and work again if you turn mail apps back on.", action: "Turn off mail apps", danger: true }))
          await change("Mail apps turned off", ...settings(box.active, box.quota_bytes, false));
      }, "btn-danger")),
    shown);
}

/**
 * Asks before keys stop working, and whether mail they scheduled goes too.
 * `remove` gets the query to add to the request.
 */
async function endAccess(ask, count, remove) {
  const messages = (n) => `${n} scheduled message${n === 1 ? "" : "s"}`;
  const tick = count > 0 && h("input", { type: "checkbox", checked: true, class: "mt-1 shrink-0" });
  if (!await confirm({ ...ask, danger: true, extra: tick && h("label", { class: "mt-4 flex items-start gap-3" }, tick,
    h("span", {}, h("span", { class: "block font-medium" }, `Also cancel ${messages(count)}`),
      h("span", { class: "text-muted" }, "Otherwise they are still sent at their time."))) })) return;
  const r = await remove(tick && tick.checked ? "?cancel_scheduled=true" : "");
  if (r.cancelled) toast(`${messages(r.cancelled)} cancelled`);
  if (r.scheduled) toast(`${messages(r.scheduled)} will still be sent`);
}
const scheduledBy = (d, ids) => ids.reduce((n, id) => n + (d.scheduled[id] ?? 0), 0);

function keyTable(keys, d, { change, data = d }) {
  return table(["Key", "Access", ...(d ? ["Mailbox"] : []), "Last used", "Expires", ""], keys.map((k) => [
    h("span", { class: "code" }, k.prefix + "…"), access(k), ...(d ? [k.mailbox_id ? addressOf(d, k.mailbox_id) : "All settings"] : []), when(k.last_used_at),
    k.expires_at ? when(k.expires_at) : "Never",
    live(k) ? button("Revoke", () => endAccess({ title: "Revoke this key?", text: "Anything using it stops working at once, including dashboard sessions and push devices. This cannot be undone.", action: "Revoke key" },
      scheduledBy(data, [k.key_id]), (query) => change("Key revoked", "DELETE", `/keys/${k.key_id}${query}`)), "btn-danger") : badge(k.revoked_at ? "Revoked" : "Expired")]), "No keys yet.");
}

function issueForm(boxes, call, signIn) {
  const shown = h("div", {});
  const all = [["read", "Read mail"], ["push", "Read mail and register for push"], ["send", "Send mail"], ["both", "Read and send mail"]];
  const access = field({ label: "Access", name: "access", onchange: () => draw(),
    hint: boxes.some((m) => m.receives) && "For an AI assistant that answers mail, choose Read and send mail.", options: boxes[0].receives ? all : [["send", "Send mail"]] });
  const only = h("input", { type: "checkbox", name: "only", value: "on", checked: true, class: "mt-1 shrink-0" });
  const replies = h("label", { class: "flex items-start gap-3", hidden: true }, only,
    h("span", {}, h("span", { class: "block font-medium" }, "Replies only"),
      h("span", { class: "text-muted" }, "It can answer the sender of a received message and write to nobody else. It can still read the whole mailbox and could be tricked into telling a sender what is in it, so give an assistant a mailbox of its own.")));
  const draw = () => { replies.hidden = access.querySelector("select").value !== "both"; };
  // A send-only address takes send keys only.
  const pick = (id) => {
    const box = boxes.find((m) => m.mailbox_id === id);
    access.querySelector("select").replaceChildren(...(box.receives ? all : [["send", "Send mail"]]).map(([v, t]) => h("option", { value: v }, t)));
    draw();
  };
  const node = form({ action: "Create key",
    fields: [
      boxes.length > 1 && field({ label: "Mailbox", name: "mailbox", options: boxes.map((m) => [m.mailbox_id, m.address + (m.receives ? "" : " (send only)")]),
        onchange: (e) => pick(e.target.value) }),
      access, replies,
      field({ label: "Expires", name: "expires", options: [["", "Never"], ["86400", "In 1 day"], ["2592000", "In 30 days"], ["31536000", "In 1 year"]] }),
    ].filter(Boolean),
    save: async ({ mailbox = boxes[0].mailbox_id, access, only, expires }) => {
      const key = await call("POST", "/keys", { mailbox_id: mailbox, scope: { send: "mail:send", both: only ? "mail:reply" : "mail:read_send" }[access] ?? "mail:read",
        push_register: access === "push", ...(expires && { expires_in_seconds: Number(expires) }) });
      shown.replaceChildren(secret({ title: "New key", value: key.token, text: "Copy it now. It is not shown again.",
        extra: button("Open in this dashboard", () => signIn(key.token)) }));
    } });
  return h("div", { class: "space-y-4" }, node, shown);
}

/** An admin key for programs. Only a person signed in with a password makes one, typing it again. */
function adminKeyForm(call) {
  const shown = h("div", {});
  const node = form({ action: "Create admin key",
    fields: [field({ label: "Your password", name: "password", type: "password", required: true, autocomplete: "current-password",
      hint: "Type it again to confirm it is you." })],
    save: async ({ password }, el) => {
      const key = await call("POST", "/keys/admin", { password }).catch((e) => {
        throw e.code === "wrong_password" ? new ApiError(e.status, "not_your_password") : e;
      });
      el.reset();
      const box = secret({ title: "New admin key", value: key.token,
        text: "It manages domains, mailboxes and other keys, but cannot read mail. Copy it into the program or a password manager now. It is not shown again." });
      shown.replaceChildren(box);
      // Bring the key into view, ready to copy.
      box.scrollIntoView({ block: "nearest" });
      box.querySelector("button")?.focus();
    } });
  return h("div", { class: "space-y-4" }, node, shown);
}

async function keys(key, _, { reload, signIn }) {
  const { base, call, change } = context(key, reload);
  // Pasted keys have no person behind them, so they cannot make admin keys.
  const [d, person] = await Promise.all([call("GET", ""), request(key, "GET", "account").then(() => true, () => false)]);
  const active = d.mailboxes.filter((m) => m.active);
  const old = d.keys.filter((k) => !live(k));
  return { node: page("Keys",
    section("Active keys", "Admin keys let programs change settings. They cannot read mail.", keyTable(d.keys.filter(live), d, { change })),
    section("Create a mailbox key", "Each key opens one mailbox, for reading, for sending or for both.", active.length ? issueForm(active, call, signIn)
      : h("p", { class: "text-muted" }, "First ", h("a", { href: base + "mailboxes" }, "create a mailbox"), ".")),
    section("Create an admin key", person ? "For a program that manages this account: domains, mailboxes and keys."
      : "Sign in with your email and password to create admin keys.", person && adminKeyForm(call)),
    old.length > 0 && section("Revoked and expired", null, keyTable(old, d, { change }))) };
}

/** A link to show once on the next render of the People page. */
let shownLink = null;

/** People who sign in with a password: admins, and mailbox users whose password also opens mail apps. */
async function people(key, _, { reload }) {
  const { call, change } = context(key, reload), d = await call("GET", "");
  const boxes = d.mailboxes.filter((m) => m.active);
  const result = h("div", { role: "status", class: "empty:hidden mb-10" });
  // Without system mail the server hands back the link: show it once, above the updated list.
  if (shownLink) {
    result.append(secret({ title: `Password link for ${shownLink.who}`, value: shownLink.link,
      text: "This server cannot send email, so pass this link on yourself. It works once, within 7 days." }));
    shownLink = null;
  }
  const told = (value, who) => {
    const sent = value.password_link ?? value;
    if (sent?.emailed_to) toast(`Password link sent to ${sent.emailed_to}`);
    // Without FAY_PUBLIC_URL the server only knows the path; this page knows its own address.
    else if (sent?.link) shownLink = { who, link: new URL(sent.link, location.origin).href };
    else toast(`${who} can now sign in here`);
  };
  const role = (p) => p.admin ? badge("Admin", "info") : h("span", { class: "break-all" }, addressOf(d, p.mailbox_id));
  const row = (p) => [
    h("div", { class: "min-w-0" }, h("p", { class: "break-all font-medium" }, p.email),
      p.recovery_email && h("p", { class: "hint break-all" }, "Recovery: " + p.recovery_email)),
    role(p),
    p.password_set ? seen(p.last_sign_in_at) : badge("No password yet", "warn"),
    p.two_factor ? badge("On", "good") : "Off",
    h("div", { class: "flex flex-wrap gap-2" },
      button("Send password link", async () => {
        if (await confirm({ title: `Send ${p.email} a password link?`, action: "Send link",
          text: `The link goes to ${p.recovery_email ?? p.email} and lets them choose a new password. Their current password keeps working until they do.` }))
          told(await call("POST", `/people/${p.identity_id}/link`), p.email);
      }),
      p.two_factor && !p.key_ids.includes(key.key_id) && button("Reset two-step", async () => {
        if (await confirm({ title: `Turn off two-step sign-in for ${p.email}?`, action: "Turn off",
          text: "Do this only if you are sure it is them and they can't get codes. They will sign in with their password alone until they turn it on again, and they are emailed about it." }))
          await change("Two-step sign-in turned off", "DELETE", `/people/${p.identity_id}/two-factor`);
      }),
      !p.key_ids.includes(key.key_id) && button("Remove", () => endAccess({ title: `Remove ${p.email}?`, action: "Remove",
          text: p.admin ? "They can no longer manage this tenant. Their sign-in still opens any other account." : "They can no longer sign in to this mailbox, in the dashboard or in mail apps." },
        scheduledBy(d, p.key_ids), (query) => change("Removed", "DELETE", `/people/${p.identity_id}${query}`))))];
  const add = async (body, who, form) => {
    const value = await call("POST", "/people", body);
    form.reset();
    told(value, who);
    reload();
  };
  return { node: page("People",
    h("p", { class: "-mt-5 mb-6 max-w-[68ch] text-muted" }, "People sign in to the dashboard with their email address and a password. API keys on the Keys page are for programs."),
    result,
    section("Who can sign in", null, table(["Person", "Opens", "Last sign-in", "Two-step", ""], d.members.map(row), "Nobody signs in with a password yet.")),
    h("div", { class: "columns" },
      section("Add an admin", "Admins manage domains, mailboxes, keys and people. They cannot read mail.",
        form({ wide: true, action: "Add admin", fields: [field({ label: "Email", name: "email", type: "email", required: true, autocomplete: "off" })],
          save: ({ email }, node) => add({ email: email.trim() }, email.trim(), node) })),
      section("Let someone use a mailbox", "They sign in with the mailbox's address. The same password signs in mail apps, if the mailbox allows them.",
        boxes.length ? form({ wide: true, action: "Add mailbox user", fields: [
          field({ label: "Mailbox", name: "mailbox", options: boxes.map((m) => [m.mailbox_id, m.address]) }),
          field({ label: "Recovery address", name: "recovery", type: "email", required: true, autocomplete: "off",
            hint: "Somewhere else they read mail. Password links go here, since they may not be able to open the mailbox." })],
          save: ({ mailbox, recovery }, node) => add({ mailbox_id: mailbox, recovery_email: recovery.trim() }, addressOf(d, mailbox), node) })
        : h("p", { class: "text-muted" }, "Create a mailbox first.")))) };
}

/**
 * Budget packs: instead of stopping at the monthly limit or full storage,
 * the service adds a pack, up to a cap someone here agreed to. Hidden while
 * the operator has packs off, unless a cap is still set.
 */
function budgetSection(b, me, change) {
  if (!b || (!b.available && b.cap == null)) return null;
  const owner = b.owner_email && me && b.owner_email.toLowerCase() === me.toLowerCase();
  const may = me && (b.role === "admin" || owner);
  const price = (p) => p ? ` (${p})` : "";
  const sizes = `A pack is ${b.recipients.toLocaleString()} recipients${price(b.recipients_price)} or ${bytes(b.storage_bytes)} of storage${price(b.storage_price)}.`;
  const state = b.cap == null ? h("p", {}, "Off. Sending stops at the monthly limit, and new mail is held while storage is full.")
    : h("div", { class: "space-y-3" },
      h("p", {}, `On, up to ${b.cap} packs a month.`),
      h("div", { class: "max-w-md" }, usage("Packs this month", b.used, b.cap)),
      b.by && h("p", { class: "hint" }, `Turned on or changed by ${b.by}, `, when(b.at), "."));
  const paused = !b.available && b.cap != null
    && h("p", { class: "notice notice-warn", role: "status" }, "No packs are added right now: they need a paid plan and the service to offer them.");
  if (!may) return section("Budget", sizes, h("div", { class: "space-y-4" }, state, paused,
    h("p", { class: "text-muted" }, b.role === "owner" && b.owner_email ? `Only the account owner, ${b.owner_email}, can change this.` : "Sign in with your email and password to change this.")));
  // Written as the server writes it into the stored sentence.
  const worst = (n) => {
    if (!b.price_each || !(n >= 1)) return "…";
    const cents = b.price_each.cents * Math.floor(n);
    return b.price_each.prefix + Math.floor(cents / 100) + (cents % 100 ? "." + String(cents % 100).padStart(2, "0") : "");
  };
  const consent = (n) => b.consent_template.replace("{cap}", n || "…").replace("{worst}", worst(n));
  const hint = (n) => `${b.price_each ? `At most ${worst(n)} a month. ` : ""}Counts both kinds. The count starts again on the 1st, UTC.`;
  const text = h("span", { class: "text-muted" }, consent(b.cap ?? 5));
  const cap = field({ label: "Packs a month, at most", name: "cap", type: "number", min: "1", max: "100", step: "1", required: true,
    value: String(b.cap ?? 5), hint: hint(b.cap ?? 5),
    oninput: (e) => { text.textContent = consent(e.target.value); cap.querySelector(".hint").textContent = hint(e.target.value); } });
  const agree = h("label", { class: "flex max-w-xl items-start gap-3" },
    h("input", { type: "checkbox", name: "consent", value: "on", required: true, class: "mt-1 shrink-0" }), text);
  const off = b.cap != null && button("Turn off", async () => {
    if (await confirm({ title: "Turn off budget packs?", action: "Turn off",
      text: "Sending will stop at the monthly limit and new mail will be held while storage is full. Packs already added this month stay. The owner is emailed." }))
      await change("Budget packs turned off", "PUT", "/budget", { cap: null });
  });
  return section("Budget", `When this account reaches its monthly recipient limit or its storage, the service can add a pack instead of stopping. ${sizes}`,
    h("div", { class: "space-y-6" }, state, paused,
      b.available && form({ action: b.cap == null ? "Turn on packs" : "Save cap", fields: [cap, agree], extra: off || undefined,
        save: ({ cap: n }) => change(b.cap == null ? "Budget packs turned on" : "Cap saved", "PUT", "/budget", { cap: Number(n), consent: true }) }),
      !b.available && off));
}

async function sending(key, [id], { reload }) {
  const { base, call, change } = context(key, reload);
  if (id) return sendPage(base, await call("GET", "/sends/" + id), { call, reload });
  const [d, budget, me, recent] = await Promise.all([call("GET", ""), call("GET", "/budget").catch(() => null),
    request(key, "GET", "account").then((a) => a.email, () => null), call("GET", "/sends").catch(() => null)]);
  const settle = (s, action, done, text, label) => button(label, async () => {
    if (await confirm({ title: `${label}?`, text, action: label })) await change(done, "POST", `/sends/${s.send_id}/resolve`, { action });
  });
  // In hosted mode the service chooses the provider; the tenant only sees it.
  const managed = d.sending_managed && section("Provider",
    d.relay ? `Mail goes out through ${providerName(d.relay)}, set up for this account by the service.`
    : d.platform_sending ? "Mail goes out through the service. Each domain can send once its DKIM records are in place."
    : "The service has not set up sending yet.");
  return { node: page("Sending",
    d.unresolved_sends.length > 0 && section("Unknown outcomes", "FayMail cannot tell whether these messages were sent. Look them up at the provider before choosing. Sending again can deliver a second copy.",
      table(["Recipients", "Mailbox", "Since", ""], d.unresolved_sends.map((s) => [h("span", { class: "break-all" }, s.recipients.join(", ")), addressOf(d, s.mailbox_id), when(s.updated_at),
        h("div", { class: "flex flex-wrap gap-2" },
          settle(s, "accepted", "Marked as accepted", "Choose this if the provider has the message.", "Mark accepted"),
          settle(s, "failed", "Marked as failed", "Choose this if the provider never got it and it should not be sent.", "Mark failed"),
          settle(s, "retry", "Queued again", "If the provider already has this message, recipients will get it twice.", "Send again"))]))),
    recent && recentSends(recent, base, call),
    managed || providerSection(d.relay,
      d.relay ? h("span", { class: "inline-flex flex-wrap items-center gap-x-2 gap-y-1" }, `Using ${providerName(d.relay)}.`, relayStatus({ active: d.relay_active }),
        !d.relay_active && h("a", { class: "text-accent", href: `#/admin/${key.tenant_id}/server` }, "How to restart it"),
        "Saving replaces the credentials. Changes take effect after the relay restarts on the server.")
      : "Mail goes out through your own account. Changes take effect after the relay restarts on the server.",
      (body) => change("Provider saved. Restart the relay on the server to use it.", "PUT", "/relay", body)),
    !d.sending_managed && reportsSection(d.callbacks, key.tenant_id, (body, done) => change(done, "PUT", "/callbacks", body)),
    d.tenant.plan || d.sending_managed
      ? section("Daily limit", `${d.tenant.daily_recipients.toLocaleString()} recipients a day${d.tenant.monthly_recipients != null ? ` and ${d.tenant.monthly_recipients.toLocaleString()} a month` : ""}, set by ${d.tenant.plan ? "your plan" : "the service"}. The day resets at midnight UTC, the month on the 1st.`)
    : section("Daily limit", null, form({ action: "Save limit", fields: [field({ label: "Recipients per day", name: "n", type: "number", min: "0", max: "2147483647", step: "1", required: true,
      value: String(d.tenant.daily_recipients), hint: "Resets at midnight UTC. Zero stops new messages." })],
    save: ({ n }) => change("Daily limit saved", "PUT", "/sending", { daily_recipients: Number(n) }) })),
    budgetSection(budget, me, change),
    section("Blocked recipients", "FayMail blocks an address after a permanent bounce or a spam complaint. An address that unsubscribed gets no more bulk mail, but still gets messages sent without an unsubscribe link. The newest 100 are listed.",
      table(["Address", "Reason", "Since", ""], d.suppressions.map((s) => [h("span", { class: "break-all" }, s.address), { bounced: "Bounced", complained: "Marked as spam", manual: "Blocked by an admin", unsubscribed: "Unsubscribed from bulk mail" }[s.reason], when(s.created_at),
        button("Unblock", async () => {
          if (await confirm({ title: `Unblock ${s.address}?`, text: "Mailing addresses that bounce or complain harms your sending reputation.", action: "Unblock" }))
            await change("Address unblocked", "DELETE", "/suppressions/" + encodeURIComponent(s.address));
        })]), "No blocked addresses."),
      form({ action: "Block address", fields: [field({ label: "Address to block", name: "address", type: "email", required: true, autocomplete: "off" })],
        save: ({ address }) => change("Address blocked", "POST", "/suppressions", { address }) }))) };
}

async function notifications(key, [filter = ""], { reload }) {
  const { base, call } = context(key, reload);
  const query = filter && "status=" + encodeURIComponent(filter);
  const [d, first] = await Promise.all([call("GET", ""), call("GET", "/notifications?" + query)]);
  let jobs = first.notifications, more = first.has_more;
  const body = h("div", { class: "space-y-4" });
  const draw = () => body.replaceChildren(table(["Status", "Mailbox", "Type", "Created", "Attempts", ""], jobs.map((j) => [
    h("div", {}, status(j.status), j.error && h("div", { class: "hint mt-1" }, reason(j.error), j.http_status && ` (HTTP ${j.http_status})`)),
    addressOf(d, j.mailbox_id), modes[j.kind], when(j.created_at), j.attempts,
    ["exhausted", "cancelled"].includes(j.status) ? button("Replay", async () => {
      await call("POST", `/notifications/${j.id}/replay`);
      Object.assign(j, { status: "queued", error: null, http_status: null, attempts: 0 });
      toast("Queued again");
      draw();
    }) : ""]), filter ? "None with this status." : "No notifications yet. Turn on a webhook or push in a mailbox's settings."),
  more ? button("Load older", async () => {
    const next = await call("GET", `/notifications?before=${jobs.at(-1).id}&${query}`);
    jobs = [...jobs, ...next.notifications];
    more = next.has_more;
    draw();
  }) : "");
  draw();
  const tabs = [["", "All"], ["queued", "Queued"], ["delivered", "Delivered"], ["exhausted", "Gave up"], ["cancelled", "Cancelled"]];
  return { node: page("Notifications",
    h("nav", { "aria-label": "Filter by status", class: "mb-6 flex flex-wrap gap-1" }, tabs.map(([id, label]) =>
      h("a", { class: "nav", href: base + "notifications" + (id && "/" + id), "aria-current": id === filter && "page" }, label, id && d.notifications[id] ? ` ${d.notifications[id]}` : ""))),
    body) };
}

const ACTIONS = {
  "admin.issued": "Admin key issued", "admin.invited": "Admin invited", "person.added": "Person added", "person.removed": "Person removed",
  "person.link": "Password link sent", "callback.updated": "Delivery reports changed", "domain.claimed": "Domain added", "domain.verified": "Domain verified",
  "key.issued": "Key created", "key.revoked": "Key revoked", "mailbox.created": "Mailbox created", "mailbox.updated": "Mailbox settings changed",
  "mailbox.recovered": "Held mail released", "mailbox.notifications.off": "Notifications turned off", "mailbox.notifications.push": "Push notifications turned on",
  "mailbox.notifications.webhook": "Webhook saved", "notification.replayed": "Notification replayed", "relay.updated": "Sending provider changed",
  "send.resolved.accepted": "Unknown send marked accepted", "send.resolved.failed": "Unknown send marked failed", "send.resolved.retry": "Unknown send queued again",
  "admin.email_sign_in": "Signed in by email link", "platform.updated": "Account changed by the service", "relay.removed": "Moved to the service's sending",
  "platform.trial_ended": "Trial ended", "tenant.signed_up": "Account created",
  "suppression.added": "Address blocked", "suppression.removed": "Address unblocked", "tenant.quota": "Storage limit changed", "tenant.sending": "Daily limit changed",
  "budget.changed": "Budget packs changed", "mailbox.opens.on": "Open tracking turned on", "mailbox.opens.off": "Open tracking turned off", "suppression.unsubscribed": "Recipient unsubscribed",
  "send.cancelled": "Message cancelled",
  "forward.added": "Forwarding address added", "forward.removed": "Forwarding address removed", "forward.resumed": "Forwarding started again",
  "forward.confirmed": "Forwarding confirmed", "forward.stopped": "Forwarding stopped", "forward.paused": "Forwarding paused after a bounce or spam report",
  "forward.keep_on": "Forwarded mail also stays", "forward.keep_off": "Forwarded mail no longer stays",
  "forward.outside_on": "Forwarding outside the account allowed", "forward.outside_off": "Forwarding outside the account switched off",
  "alias.created": "Address added", "alias.removed": "Address removed", "domain.catch_all_on": "Catch-all turned on", "domain.catch_all_off": "Catch-all turned off",
  "import.started": "Import started", "import.finishing": "Import finishing", "import.finished": "Import finished",
  "import.cancelled": "Import cancelled", "import.secret_deleted": "Import password deleted", "import.password_changed": "Import password changed",
};
async function activity(key, _, { reload }) {
  const { call } = context(key, reload), d = await call("GET", "");
  const prefix = new Map(d.keys.map((k) => [k.key_id, k.prefix]));
  const person = new Map((d.members ?? []).flatMap((p) => p.key_ids.map((id) => [id, p.email])));
  const subject = (a) => d.mailboxes.find((m) => m.mailbox_id === a.subject)?.address ?? (prefix.has(a.subject) ? prefix.get(a.subject) + "…" : /^(tenant|platform)\.|^forward\.outside/.test(a.action) ? "" : a.subject);
  return { node: page("Activity", h("p", { class: "-mt-5 mb-6 text-muted" }, "The last 50 changes to this tenant."),
    table(["Change", "Subject", "By", "When"], d.audit.map((a) => [ACTIONS[a.action] ?? a.action, h("span", { class: "break-all" }, subject(a)),
      a.actor ? (person.has(a.actor) ? h("span", { class: "break-all" }, person.get(a.actor)) : h("span", { class: "code" }, (prefix.get(a.actor) ?? "Unknown") + "…")) : ["suppression.unsubscribed", "forward.confirmed", "forward.stopped"].includes(a.action) ? "The recipient" : a.action === "forward.paused" ? "FayMail" : "Operator", when(a.occurred_at)]), "No changes yet.")) };
}

/** Self-hosted only: what this server runs, and the commands that apply changes. */
async function server(key, _, { reload }) {
  const { call } = context(key, reload);
  const s = await call("GET", "/server");
  const command = (cmd, text) => h("li", { class: "space-y-1" }, h("p", { class: "code" }, cmd), h("p", { class: "text-muted" }, text));
  return { node: page("Server",
    serverCard(s, { relay: s.relay }),
    section("Apply changes", "Some changes only take effect when you run a command on the server, from the FayMail folder.",
      h("ul", { class: "max-w-2xl space-y-5" },
        command("./deploy relay", "After saving or changing a provider on the Sending page, or deleting a tenant that had one. Restarts the sending relay with the new settings; messages in progress finish first."),
        command("./relay apply", "The same, when FayMail runs without ./deploy, as in the setup guide."),
        command("./deploy up", "After changing the server's environment, such as mail storage, mail apps or sending for tenants."))),
    section("Operator console", "Tenants, plans and server-wide settings are in the operator console. It opens next to this tenant when you sign in with an operator account: run ./deploy invite with --operator for your email.")) };
}

export const adminViews = { overview, domains, mailboxes, keys, people, sending, notifications, activity, server };
