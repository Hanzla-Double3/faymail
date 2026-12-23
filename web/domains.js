// The Domains page. Setting a domain up has two steps: prove it, then add the
// records that let it send. The server lists the records and looks them up.
import { badge, button, copyButton, field, form, h, page, section, toast } from "./ui.js";

/** Platform sending per domain, from the SES identity's or the Resend domain's state. */
const SENDING = { creating: ["Sending: setting up", "warn"], pending: ["Sending: waiting for DNS", "warn"], failed: ["Sending: records not found", "warn"],
  verified: ["Can send", "good"], conflict: ["Cannot send", "bad"], refused: ["Sending: on hold", "warn"] };
const FOUND = { true: ["Found", "good"], false: ["Not found yet", "warn"], null: ["Could not check", ""] };
const LABEL = { ownership: "Required", sending: "Required", policy: "Recommended", receiving: "To receive mail" };
const pathOf = (x) => `/domains/${encodeURIComponent(x.domain)}`;

/** Says on top of a page which domains cannot send yet, until they can. `base` links to the Domains page. */
export function setupBanner(d, base) {
  const left = d.domains.filter((x) => x.setup === "records");
  if (!left.length) return null;
  const names = left.map((x) => x.domain);
  const shown = names.length > 3 ? `${names.slice(0, 2).join(", ")} and ${names.length - 2} more` : names.join(", ");
  return h("div", { class: "notice notice-warn mb-8 max-w-2xl space-y-1", role: "status", "data-setup-banner": "" },
    h("p", { class: "font-medium wrap-anywhere" }, `One step left for ${shown}`),
    h("p", {}, `${names.length === 1 ? "The domain is yours, but it" : "These domains are yours, but they"} cannot send mail until the sending records are in DNS. `,
      base ? h("a", { href: base + "domains" }, "Add the records") : "Add the records listed below", "."));
}

/** 1 Verify domain, 2 Add records, done. */
function steps(x) {
  const at = x.setup === "verify" ? 0 : x.setup === "done" ? 3 : 1;
  const last = x.sending_by === "service" ? "Sending on" : "Ready";
  return h("ol", { class: "flex flex-wrap items-center gap-x-5 gap-y-2", "aria-label": "Setup steps" }, ["Verify domain", "Add records", last].map((text, i) =>
    h("li", { class: "flex items-center gap-2", "aria-current": i === at ? "step" : null },
      h("span", { class: `badge ${i < at ? "badge-good" : i === at ? "badge-info" : ""}`, "aria-hidden": "true" }, i < at ? "✓" : i === 2 ? "○" : String(i + 1)),
      h("span", { class: i === at ? "font-medium" : "text-muted" }, text, i < at && h("span", { class: "sr-only" }, " (done)")))));
}

/** One record with its copy buttons. `update` shows what DNS has now. */
function row(r) {
  const state = h("span", { class: "flex", "data-state": "" }, badge("Checking…"));
  const now = h("p", { class: "hint wrap-anywhere empty:hidden" });
  const line = (label, value) => h("div", { class: "flex flex-wrap items-center gap-x-3 gap-y-1" },
    h("span", { class: "w-14 text-muted" }, label), h("span", { class: "code min-w-0 flex-1" }, value), copyButton(value));
  const todo = h("div", { class: "space-y-1" }, line("Name", r.name), r.priority != null && line("Priority", String(r.priority)), line("Value", r.value));
  const only = h("span", {}, " Only if the domain has none yet.");
  const purpose = h("p", { class: "text-muted" }, r.purpose + ".", r.use === "policy" && only);
  const node = h("div", { "data-use": r.use, class: "space-y-1 border-t border-line pt-2 first:border-0 first:pt-0" },
    h("div", { class: "flex flex-wrap items-center gap-2" }, h("span", { class: "font-medium" }, r.type), state, h("span", { class: "hint" }, LABEL[r.use])),
    purpose, todo, now);
  return { node, update({ found = null, current = [] }) {
    state.replaceChildren(badge(...FOUND[found]));
    // "10 mail.example.org." reads better as a plain host.
    const others = current.map((v) => r.use === "receiving" ? v.replace(/^\d+\s+/, "").replace(/\.$/, "") : v).join(", ");
    // A second DMARC record would break the first, so there is nothing to copy.
    if (r.use === "policy") todo.hidden = only.hidden = found === true;
    now.textContent = !others ? "" : r.use === "policy" ? `Your domain has: ${others}. Keep it and add nothing.`
      : r.use === "receiving" ? (found ? `Other mail servers are listed too: ${others}. Remove them once your mail has moved, or some mail keeps going there.` : `Mail goes to ${others} now.`)
      : found ? "" : `DNS has something else there: ${others}.`;
  } };
}

function card(x, d, tools) {
  const { base, call, change, returned, redraw, addressOf } = tools;
  const rows = x.records.map((r) => [r, row(r)]);
  const of = (...uses) => rows.filter(([r]) => uses.includes(r.use)).map(([, w]) => w.node);
  const first = x.setup === "verify", open = x.setup === "records";
  const sending = of("ownership", "sending");
  const spfNow = h("span", {});
  const spf = h("p", { class: "hint max-w-3xl wrap-anywhere", "data-spf": "" }, x.spf, spfNow);
  const more = first ? [] : [
    h("div", { class: "max-w-3xl border-t border-line pt-4", "data-policy": "" }, of("policy")),
    of("receiving").length > 0 && h("div", { class: "max-w-3xl border-t border-line pt-4", "data-inbound": "true" }, of("receiving")),
  ];
  const summary = h("summary", { class: "text-accent" }, "DNS records");
  const list = [
    sending.length > 0 && h("div", { class: "max-w-3xl space-y-3", "data-records": x.domain }, sending, x.note && h("p", { class: "hint", "data-note": "" }, x.note + ".")),
    open && !sending.length && h("p", { class: "notice max-w-2xl", role: "status" }, "Getting the sending records ready. They show up here in a few seconds."),
    !first && spf, ...more,
  ];
  const folded = x.setup === "done" && h("details", { class: "space-y-3" }, summary, ...list);
  const text = first ? "Step 1 of 2: prove that the domain is yours. Add this record where you manage the domain's DNS, then press Verify. Step 2 opens right here."
    : open ? "Step 2 of 2: allow this service to send. Add these records in the same place. They are checked by themselves, and sending starts once the required ones are found."
    : x.setup === "done" && x.sending_by === "own" ? "The domain is verified. Your own sending provider lists the DKIM and SPF records it needs. Add those too."
    : x.setup === "done" && !x.sending_by ? h("span", {}, "The domain is verified. To send from it, connect a provider on the ", h("a", { href: base + "sending" }, "Sending page"), ".") : null;
  const node = h("li", { class: "space-y-4 py-5", "data-domain": x.domain },
    h("div", { class: "flex flex-wrap items-center gap-3" }, h("h3", { class: "break-all" }, x.domain), x.verified_at ? badge("Verified", "good") : badge("Waiting for DNS", "warn"),
      SENDING[x.sending] && badge(...SENDING[x.sending])),
    x.setup !== "blocked" && steps(x),
    x.sending === "refused" && h("p", { class: "hint" }, "This service cannot add more sending domains right now. Its operator has been told, and sending from this domain starts once they make room. Receiving mail is not affected."),
    x.sending === "conflict" && h("p", { class: "hint" }, "This domain is already set up for sending elsewhere on this service, so it cannot send from here. Contact the service."),
    text && h("p", { class: "max-w-2xl" }, text),
    connectSlot(x, d, { call, returned }),
    folded || list,
    (first || open) && h("p", { class: "hint max-w-2xl" }, `Some DNS providers add the domain to the name themselves. There, leave “.${x.domain}” off the end of the name. New records can take a few minutes to show up, sometimes longer.`),
    first && h("div", {}, button("Verify", () => change("Domain verified. One step left: add the sending records", "POST", `${pathOf(x)}/verify`), "btn-primary")),
    x.verified_at && catchAll(x, d, { base, change, addressOf }));

  /** Shows what DNS has. A domain that moved on gets a new card in place. */
  async function check() {
    let seen;
    try { seen = await call("GET", `${pathOf(x)}/records`); } catch { seen = { ...x, records: x.records.map((r) => ({ ...r, found: null })) }; }
    if (!node.isConnected) return;
    const shape = (v) => JSON.stringify([v.setup, v.sending, v.records.map((r) => [r.type, r.name, r.value, r.priority])]);
    if (shape(seen) !== shape(x)) {
      if (seen.setup === "done" && x.setup === "records") toast(`${x.domain} can send mail now`);
      return redraw(node, { ...x, ...seen });
    }
    seen.records.forEach((r, i) => rows[i][1].update(r));
    const mine = seen.spf_current ?? [];
    spfNow.textContent = mine.length > 1 ? ` It has ${mine.length} SPF records now, and mail servers reject that. Merge them into one: ${mine.join(" and ")}`
      : mine.length ? ` It has one now: ${mine[0]}` : "";
    if (folded) {
      const missing = seen.records.filter((r) => r.found === false).length, unknown = seen.records.some((r) => r.found == null);
      summary.textContent = missing ? `DNS records: ${missing} not found` : unknown ? "DNS records: could not check all" : "DNS records: all found";
      if (missing || unknown) folded.open = true;
    }
  }
  const started = Date.now();
  async function watch() {
    if (!document.hidden) await check();
    if (!node.isConnected || !(first || open) || Date.now() - started > 30 * 60 * 1000) return;
    setTimeout(watch, open && !sending.length ? 3000 : 15000);
  }
  return { node, watch };
}

export async function domains({ base, call, change, assistant, addressOf }, [kind, back]) {
  const d = await call("GET", "");
  const returned = kind === "connected" && back ? decodeURIComponent(back) : null;
  // Both speak about every domain, so they follow each card that changes.
  const top = h("div", {});
  const drawTop = () => top.replaceChildren(...[setupBanner(d), assistant(d)].filter(Boolean));
  const redraw = (old, x) => {
    d.domains = d.domains.map((y) => y.domain === x.domain ? x : y);
    const next = card(x, d, tools);
    old.replaceWith(next.node);
    drawTop();
    next.watch();
  };
  const tools = { base, call, change, returned, redraw, addressOf };
  drawTop();
  const cards = d.domains.map((x) => ({ x, ...card(x, d, tools) }));
  // Unfinished domains first, then the rest one after another.
  const later = cards.filter((c) => !["verify", "records"].includes(c.x.setup));
  setTimeout(async () => {
    cards.filter((c) => !later.includes(c)).forEach((c) => c.watch());
    for (const c of later) if (c.node.isConnected) await c.watch();
  });
  return { node: page("Domains",
    top,
    section("Your domains", "Each domain takes two steps: prove that you own it, then add the records that let it send.",
      cards.length ? h("ul", { class: "divide-y divide-line border-y border-line" }, cards.map((c) => c.node))
        : h("p", { class: "text-muted" }, "No domains yet. Add the first one below.")),
    section("Add a domain", null, form({ action: "Add domain",
      fields: [field({ label: "Domain", name: "domain", required: true, placeholder: "example.com", autocomplete: "off", spellcheck: "false" })],
      save: ({ domain }) => change("Domain added", "POST", "/domains", { domain: domain.trim() }) }))) };
}

/** Mail to any unknown address at a domain goes to one mailbox. Off unless turned on. */
function catchAll(x, d, { base, change, addressOf }) {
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
  const sendingPending = x.setup === "records";
  if (!x.verified_at || sendingPending || (x.verified_at && d.access?.mx) || returned === x.domain) {
    call("GET", `/domains/${encodeURIComponent(x.domain)}/connect`).then((c) => fill(c), () => fill(null));
  }
  const go = (href, label) => h("a", { class: "btn btn-primary", href, rel: "noopener noreferrer" }, label);
  function fill(c) {
    const at = c?.provider;
    const card = slot.parentElement;
    if (!card) return;
    const records = card.querySelector("[data-records]");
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
    if (c?.links.dmarc) card.querySelector("[data-policy]")?.append(h("div", { class: "pt-3" },
      h("a", { class: "btn", href: c.links.dmarc, rel: "noopener noreferrer" }, `Add DMARC at ${at}`)));
    if (c?.links.receive && returned !== x.domain) {
      // The button replaces the MX record to copy.
      card.querySelector("[data-inbound]")?.remove();
      card.insertBefore(moveStep(c, at), card.querySelector("[data-catch-all]"));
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
