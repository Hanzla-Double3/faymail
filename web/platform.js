// The platform console: every tenant's plan and limits, and sign-up settings.
// Platform keys reach no mail and no tenant settings beyond these.
import { badge, bytes, confirm, field, form, h, on, page, request, section, seen, table, toast, when } from "./ui.js";
import { declinedSection, outsideSwitch } from "./forwarding.js";
import { overview } from "./overview.js";
import { providerName, providerSection, reportsSection, serverCard } from "./providers.js";

const MB = 1048576;
const PLANS = { trial: "Trial", free: "Free", custom: "Custom" };
const toMb = (n) => String(+(n / MB).toFixed(2));
const count = (text) => text === "" ? null : Number(text);
const local = (value) => {
  const d = new Date(value);
  d.setMinutes(d.getMinutes() - d.getTimezoneOffset());
  return d.toISOString().slice(0, 16);
};

function planBadge(t) {
  if (t.suspended_at) return badge("Suspended", "bad");
  if (t.paused_at) return badge("Paused", "warn");
  if (!t.plan) return badge("Self-managed");
  return badge(PLANS[t.plan], t.plan === "trial" ? "info" : t.plan === "custom" ? "good" : "");
}

async function tenants(key, [id], { reload, info }) {
  const call = (method, path, body) => request(key, method, "platform" + path, body && { body });
  const { tenants: all } = await call("GET", "/tenants");
  const base = `#/platform/${key.key_id}/tenants`;
  const chosen = id && all.find((t) => t.tenant_id === id);
  if (chosen) return tenant(chosen, call, base, reload, await call("GET", `/tenants/${id}/sending`));
  const trials = all.filter((t) => t.plan === "trial").length;
  const suspended = all.filter((t) => t.suspended_at).length;
  const of = (used, limit, show = String) => limit == null ? show(used) : `${show(used)} of ${show(limit)}`;
  return { node: page("Tenants",
    h("p", { class: "-mt-5 mb-7 text-muted" },
      `${all.length} ${all.length === 1 ? "tenant" : "tenants"}, ${trials} on trial, ${suspended} suspended.`,
      info.mode !== "saas" && " This server runs self-hosted, so nobody can sign up. Plans still work for tenants you assign one to."),
    table(["Tenant", "Plan", "Storage", "Sent today", "Mailboxes", "Created"], all.map((t) => [
      h("div", { class: "min-w-0" }, h("a", { class: "font-medium", href: `${base}/${t.tenant_id}` }, t.name),
        t.owner_email && h("div", { class: "hint break-all" }, t.owner_email)),
      h("div", { class: "space-y-1" }, planBadge(t), t.send_held_at && (t.send_hold?.urgent_allowed ? badge("Normal mail held", "warn") : badge("Sending held", "bad")),
        t.plan === "trial" && h("div", { class: "hint" }, "Ends ", when(t.trial_ends_at))),
      of(t.used_bytes, t.quota_bytes, bytes), of(t.sent_today, t.daily_recipients),
      of(t.mailboxes, t.max_mailboxes), when(t.created_at)]), "No tenants yet.")) };
}

function tenant(t, call, base, reload, sent) {
  const save = async (changes, done) => {
    await call("PUT", "/tenants/" + t.tenant_id, changes);
    toast(done);
    reload();
  };
  const trialEnd = field({ label: "Trial ends", name: "trial_ends_at", type: "datetime-local", value: t.trial_ends_at ? local(t.trial_ends_at) : "",
    hint: "In your local time. The account moves to the free allowance, or is paused if free accounts are off, within a minute of this time. A later date ends a pause." });
  trialEnd.hidden = t.plan !== "trial";
  const limits = [
    field({ label: "Storage in MB", name: "mb", type: "number", min: "0.01", step: "any", required: true, value: toMb(t.quota_bytes) }),
    field({ label: "Recipients per day", name: "daily", type: "number", min: "0", step: "1", required: true, value: String(t.daily_recipients) }),
    field({ label: "Recipients per month", name: "monthly", type: "number", min: "0", step: "1",
      value: t.monthly_recipients == null ? "" : String(t.monthly_recipients),
      hint: `Leave empty for no limit. ${t.sent_this_month.toLocaleString()} sent this month (UTC).` }),
    field({ label: "Mailboxes", name: "mailboxes", type: "number", min: "0", step: "1", value: t.max_mailboxes == null ? "" : String(t.max_mailboxes), hint: "Leave empty for no limit." }),
    field({ label: "Domains", name: "domains", type: "number", min: "0", step: "1", value: t.max_domains == null ? "" : String(t.max_domains), hint: "Leave empty for no limit." }),
    field({ label: "Send-only addresses", name: "send_only", type: "number", min: "0", step: "1", value: t.max_send_only == null ? "" : String(t.max_send_only),
      hint: `Leave empty for no limit. ${t.send_only} in use.` }),
  ];
  const plan = field({ label: "Plan", name: "plan", value: t.plan ?? "",
    options: [...(t.plan ? [] : [["", "Self-managed (no plan)"]]), ["trial", "Trial"], ["free", "Free"], ["custom", "Custom"]],
    hint: "Moving to Trial or Free applies that allowance. Custom keeps the limits below.",
    onchange: (e) => { trialEnd.hidden = e.target.value !== "trial"; } });
  return { node: page(t.name, h("p", { class: "-mt-5 mb-7" }, h("a", { href: base }, "All tenants")),
    h("div", { class: "mb-8 flex flex-wrap items-center gap-x-4 gap-y-2 text-muted" }, planBadge(t),
      t.owner_email && h("span", { class: "break-all" }, t.owner_email), h("span", {}, "Created ", when(t.created_at)),
      h("span", {}, `${t.mailboxes} ${t.mailboxes === 1 ? "mailbox" : "mailboxes"}, ${t.domains} ${t.domains === 1 ? "domain" : "domains"}`)),
    section("Plan and limits", t.plan ? null : "This tenant was created by an operator and manages its own storage and sending limits. Giving it a plan hands them to you.",
      form({ action: "Save", fields: [plan, trialEnd, ...limits],
        save: async ({ plan: next, trial_ends_at, mb, daily, monthly, mailboxes, domains, send_only }) => {
          const changes = {};
          if (next && next !== t.plan) changes.plan = next;
          // A new trial or free plan brings its own allowance.
          if (!["trial", "free"].includes(changes.plan)) Object.assign(changes, {
            quota_bytes: Math.round(Number(mb) * MB), daily_recipients: Number(daily), monthly_recipients: count(monthly),
            max_mailboxes: count(mailboxes), max_domains: count(domains), max_send_only: count(send_only) });
          if ((changes.plan ?? t.plan) === "trial" && !changes.plan && trial_ends_at) changes.trial_ends_at = new Date(trial_ends_at).toISOString();
          await save(changes, "Tenant saved");
        } })),
    t.paused_at && section("Paused", [`Since `, on(t.paused_at), ". Sending and changes wait for an upgrade. ",
      new Date(t.paused_until) > new Date()
        ? ["Its people can read mail until ", on(t.paused_until), "."]
        : "Its grace period is over, so reading stops and new mail is refused for now.",
      t.deletes_at ? [" Unless it upgrades, it is deleted with its mail on ", on(t.deletes_at), "."] : " Nothing is deleted.",
      t.plan === "trial" && new Date(t.trial_ends_at) <= new Date()
        ? " To end the pause, move it to another plan or set a later trial end above."
        : " Moving it to another plan, or a later trial end, also ends the pause."],
      !(t.plan === "trial" && new Date(t.trial_ends_at) <= new Date())
        && h("button", { class: "btn btn-primary", onclick: () => save({ paused: false }, "Pause ended").catch((e) => toast(e.message)) }, "End pause")),
    section("Owner", "Sign-in links and account emails go to this address.",
      form({ action: "Save owner", fields: [field({ label: "Owner email", name: "owner_email", type: "email", required: true, maxlength: "254",
        value: t.owner_email ?? "", autocomplete: "off", hint: t.owner_email ? null : "None yet. Accounts made by an operator have no owner until you set one." })],
      save: ({ owner_email }) => save({ owner_email: owner_email.trim().toLowerCase() }, "Owner email saved") })),
    sending(t, save),
    provider(t, call, reload, sent),
    outsideSwitch(t, sent.forward_outside, { call, reload }),
    t.suspended_at
      ? section("Suspended", ["Since ", when(t.suspended_at, true), ". Mail still arrives within the storage limit, but its keys, sessions and IMAP do not work."],
        h("button", { class: "btn btn-primary", onclick: () => save({ suspended: false }, "Suspension lifted").catch((e) => toast(e.message)) }, "Lift suspension"))
      : section("Suspend this tenant", "Its keys, dashboard sessions and IMAP stop working at once. Mail keeps arriving within the storage limit.",
        h("button", { class: "btn btn-danger", onclick: async () => {
          if (await confirm({ title: `Suspend ${t.name}?`, text: "Everyone using this tenant loses access until you lift the suspension.", action: "Suspend tenant", danger: true }))
            save({ suspended: true }, "Tenant suspended").catch((e) => toast(e.message));
        } }, "Suspend tenant"))) };
}

/** Who sends this tenant's mail. The operator can give it its own provider. */
function provider(t, call, reload, s) {
  const apply = async (method, path, body, done) => {
    await call(method, `/tenants/${t.tenant_id}${path}`, body);
    toast(done);
    reload();
  };
  const activate = "Run ./deploy relay on the server to activate it.";
  const current = s.relay
    ? h("p", { class: "mb-6 flex flex-wrap items-center gap-3" }, badge("Own provider", "info"), `${providerName(s.relay)}, changed `, when(s.relay.updated_at),
      s.platform_sending && h("button", { class: "btn", onclick: async () => {
        if (await confirm({ title: "Use the service's sending?", text: `${t.name} stops sending through its own provider. Its domains then need DKIM records for the service. ${activate}`, action: "Switch" }))
          apply("DELETE", "/relay", undefined, `Switched. ${activate}`).catch((e) => toast(e.message));
      } }, "Use the service's sending instead"))
    : h("p", { class: "mb-6 flex flex-wrap items-center gap-3" },
      s.platform_sending ? [badge("Service sending", "good"), "Sends through the service's own provider."] : [badge("Not set up", "warn"), "This tenant cannot send until it has a provider."]);
  return [
    providerSection(s.relay, [current, s.relay ? "Saving replaces its credentials." : "Give this tenant its own provider, for example a company that brings its own Amazon SES account.", " ", activate],
      (body) => apply("PUT", "/relay", body, `Provider saved. ${activate}`)),
    s.relay && reportsSection(s.callbacks, t.tenant_id, (body, done) => apply("PUT", "/callbacks", body, done)),
  ];
}

function allowance(prefix, s) {
  return [
    field({ label: "Storage in MB", name: prefix + "_mb", type: "number", min: "0.01", step: "any", required: true, value: toMb(s[prefix + "_quota_bytes"]) }),
    field({ label: "Recipients per day", name: prefix + "_daily_recipients", type: "number", min: "0", step: "1", required: true, value: String(s[prefix + "_daily_recipients"]) }),
    field({ label: "Mailboxes", name: prefix + "_mailboxes", type: "number", min: "0", step: "1", required: true, value: String(s[prefix + "_mailboxes"]) }),
    field({ label: "Domains", name: prefix + "_domains", type: "number", min: "0", step: "1", required: true, value: String(s[prefix + "_domains"]) }),
    field({ label: "Recipients per month", name: prefix + "_monthly_recipients", type: "number", min: "0", step: "1",
      value: s[prefix + "_monthly_recipients"] == null ? "" : String(s[prefix + "_monthly_recipients"]), hint: "Empty means no monthly limit." }),
  ];
}

const SLOTS = 4;

/** One plan card. A card without a name is left off the page. */
function planSlot(i, p = {}) {
  const n = (name) => `plan${i}_${name}`;
  return h("details", { class: "rounded-md border border-line p-4", open: Boolean(p.name) },
    h("summary", { class: "cursor-pointer font-medium" }, p.name ? `Plan ${i + 1}: ${p.name}` : `Plan ${i + 1} (not shown)`),
    h("div", { class: "mt-4 grid gap-4 md:grid-cols-2" },
      field({ label: "Name", name: n("name"), maxlength: "40", value: p.name ?? "", hint: "Leave empty to hide this card." }),
      field({ label: "Price", name: n("price"), maxlength: "20", value: p.price ?? "", placeholder: "$3" }),
      field({ label: "Period", name: n("period"), maxlength: "30", value: p.period ?? "", placeholder: "a month" }),
      field({ label: "Button text", name: n("button"), maxlength: "30", value: p.button ?? "", placeholder: "Get started" }),
      h("div", { class: "md:col-span-2" }, field({ label: "Summary", name: n("summary"), maxlength: "160", value: p.summary ?? "" })),
      h("div", { class: "md:col-span-2" }, field({ label: "Features", name: n("features"), rows: 5, value: (p.features ?? []).join("\n"),
        hint: "One per line, up to 10." })),
      h("div", { class: "md:col-span-2" }, field({ label: "Button link", name: n("url"), maxlength: "500", value: p.url ?? "",
        hint: "An https:// address or a path. Empty leads to the sign-up form." })),
      h("div", { class: "md:col-span-2" }, toggle(n("highlight"), "Highlight this plan", "Draws attention to it on the page.", Boolean(p.highlight)))));
}

function readPlans(v) {
  const plans = [];
  for (let i = 0; i < SLOTS; i++) {
    const get = (name) => (v[`plan${i}_${name}`] ?? "").trim();
    if (!get("name")) continue;
    const card = { name: get("name"), price: get("price"), highlight: v[`plan${i}_highlight`] === "on",
      features: get("features").split("\n").map((f) => f.trim()).filter(Boolean) };
    for (const key of ["period", "summary", "button", "url"]) if (get(key)) card[key] = get(key);
    plans.push(card);
  }
  return plans;
}

function readLinks(text) {
  return text.split("\n").map((line) => line.trim()).filter(Boolean).map((line) => {
    const at = line.lastIndexOf("|");
    if (at < 1) throw new Error(`Write each link as Label | URL: "${line}"`);
    return { label: line.slice(0, at).trim(), url: line.slice(at + 1).trim() };
  });
}

function productPage(key, s, reload) {
  return section("Product page", "Plan cards and footer links on the public page. Prices are display text only: FayMail does not charge. Set each customer's limits on their tenant.",
    form({ action: "Save product page", wide: true, fields: [h("div", { class: "max-w-3xl space-y-4" },
      ...Array.from({ length: SLOTS }, (_, i) => planSlot(i, s.plans[i])),
      field({ label: "Note under the plans", name: "plans_note", maxlength: "300", value: s.plans_note ?? "",
        hint: "For example: Each recipient counts as one send." }),
      field({ label: "Footer links", name: "legal_links", rows: 4, value: s.legal_links.map((l) => `${l.label} | ${l.url}`).join("\n"),
        hint: "One per line, as Label | URL. For example: Terms | https://example.com/terms" }))],
    save: async (v) => {
      const body = { plans: readPlans(v), plans_note: v.plans_note.trim() || null, legal_links: readLinks(v.legal_links) };
      await request(key, "PUT", "platform/settings", { body });
      toast("Product page saved");
      reload();
    } }));
}

const share = (n, of) => of ? `${+(n * 100 / of).toFixed(2)}%` : "0%";
const REASONS = { bounces: "of too many hard bounces", complaints: "of too many spam complaints", operator: "you held it",
  provider: "Amazon SES paused its SES tenant" };

/** The last 7 days of sending, the ramp, and holding or releasing sending. */
function sending(t, save) {
  const x = t.sending ?? { recipients: 0, bounces: 0, complaints: 0 };
  const act = (changes, done) => save(changes, done).catch((e) => toast(e.message));
  const ramping = t.daily_limit < t.daily_recipients;
  const stats = [`In the last 7 days${t.send_held_at ? "" : " (or since the last release)"}: ${x.recipients.toLocaleString()} recipients, `,
    `${x.bounces.toLocaleString()} hard bounces (${share(x.bounces, x.recipients)}), `,
    `${x.complaints.toLocaleString()} spam complaints (${share(x.complaints, x.recipients)}).`,
    ramping ? ` New account: it can send ${t.daily_limit.toLocaleString()} a day for now, rising each week up to ${t.daily_recipients.toLocaleString()}.` : ""];
  const lift = ramping && h("button", { class: "btn", onclick: () => act({ ramp_lifted: true }, "Full daily limit given") }, "Give full daily limit");
  if (t.send_held_at) {
    const hold = t.send_hold ?? {};
    const counted = hold.reason === "provider"
      ? `SES gave this cause: ${hold.cause ?? "none"}. Resume the tenant in the SES console; the hold then ends within ten minutes. `
      : hold.reason !== "operator" && hold.recipients != null
      ? `At the time, ${hold.bounces.toLocaleString()} hard bounces and ${hold.complaints.toLocaleString()} spam complaints came from ${hold.recipients.toLocaleString()} recipients. ` : "";
    const release = h("button", { class: "btn btn-primary", onclick: () => act({ send_held: false }, "Sending released") }, "Release sending");
    if (hold.urgent_allowed) return section("Normal mail held", ["Since ", when(t.send_held_at), `, because ${REASONS[hold.reason] ?? "of a limit"}. `, counted,
      "Urgent sends, such as sign-in codes, still go out. They stop too when bounces pass twice your limit, with at least 20 of them. ",
      "Releasing starts the 7-day count again. ", ...stats],
      h("div", { class: "flex flex-wrap gap-3" }, release,
        h("button", { class: "btn btn-danger", onclick: () => act({ send_held: true }, "All sending held") }, "Hold urgent sends too"), lift));
    return section("Sending held", ["Since ", when(t.send_held_at), `, because ${REASONS[hold.reason] ?? "of a limit"}. `, counted,
      "It can still receive and read mail. Releasing starts the 7-day count again. ", ...stats],
      h("div", { class: "flex flex-wrap gap-3" },
        release, lift));
  }
  return section("Sending", stats, h("div", { class: "flex flex-wrap gap-3" },
    h("button", { class: "btn btn-danger", onclick: async () => {
      if (await confirm({ title: `Hold sending for ${t.name}?`, text: "Its mail stops going out, including mail already queued, until you release it. Its owner is emailed. Receiving and reading keep working.", action: "Hold sending", danger: true }))
        act({ send_held: true }, "Sending held");
    } }, "Hold sending"), lift));
}

function toggle(name, label, text, checked) {
  return h("label", { class: "flex items-start gap-3" },
    h("input", { type: "checkbox", name, value: "on", checked, class: "mt-1 shrink-0" }),
    h("span", {}, h("span", { class: "block font-medium" }, label), h("span", { class: "text-muted" }, text)));
}

/** What the server runs on. Set in its environment, so read-only here. */
async function settings(key, _, { reload, info }) {
  const [s, server, people, { declined }] = await Promise.all([request(key, "GET", "platform/settings"), request(key, "GET", "platform/server"),
    request(key, "GET", "platform/identities"), request(key, "GET", "platform/forwarding/declined")]);
  const hosted = info.mode === "saas";
  const group = (title, text, fields) => h("fieldset", { class: "space-y-4" },
    h("legend", { class: "mb-1 text-base font-semibold" }, title), text && h("p", { class: "text-muted" }, text), fields);
  return { node: page("Platform settings",
    h("div", { class: "mb-10" }, serverCard(server)),
    h("div", { class: "mb-10" }, section("Sign-ins", `People who sign in with an email and password. Add someone with ./deploy invite. ${info.key_signin === false
      ? "Signing in with a pasted key is off."
      : "Pasted keys still sign in too. Set FAY_KEY_SIGNIN=off once everyone here has signed in with a password."}`,
      table(["Email", "Password", "Last sign-in", "Two-step", ""], people.data.map((p) => [h("span", { class: "break-all" }, p.email),
        p.password_set ? "Set" : badge("Link sent", "warn"), seen(p.last_sign_in_at),
        p.two_factor ? badge("On", "good") : "Off",
        p.two_factor && h("button", { type: "button", class: "btn", onclick: async () => {
          if (!await confirm({ title: `Turn off two-step sign-in for ${p.email}?`, action: "Turn off",
            text: "Do this only if you are sure it is them and they can't get codes. They are emailed about it." })) return;
          try {
            await request(key, "DELETE", `platform/identities/${p.identity_id}/two-factor`);
            toast("Two-step sign-in turned off");
            reload();
          } catch (e) { toast(e.message); }
        } }, "Reset two-step")]), "Nobody yet."))),
    h("div", { class: "mb-10" }, declinedSection(key, declined, reload)),
    !hosted && h("p", { class: "notice mb-8 max-w-2xl" }, "This server runs self-hosted, so sign-up is off. Set FAY_MODE=saas to show the product page and let people sign up. The allowances below still apply when you put a tenant on Trial or Free."),
    form({ action: "Save settings", wide: true, fields: [h("div", { class: "grid max-w-3xl gap-10 md:grid-cols-2" },
      hosted && h("div", { class: "md:col-span-2" }, toggle("signups_open", "Allow sign-up", "Anyone with an email address can create an account from the product page.", s.signups_open)),
      group("Trial", "New accounts start here.", [
        field({ label: "Length in days", name: "trial_days", type: "number", min: "0", max: "365", step: "1", required: true, value: String(s.trial_days),
          hint: "0 skips the trial, so new accounts start on the free allowance." }),
        ...allowance("trial", s)]),
      group("Free", "Where accounts go when their trial ends.", [
        toggle("free_enabled", "Offer a free allowance", "When off, accounts pause at the end of their trial until they upgrade.", s.free_enabled),
        ...allowance("free", s)]),
      h("div", { class: "md:col-span-2 md:max-w-sm" }, field({ label: "Send-only addresses per account", name: "send_only_addresses", type: "number", min: "0", step: "1",
        required: true, value: String(s.send_only_addresses),
        hint: "For codes and notifications. They do not count toward mailboxes. Applies to trial and free accounts and to accounts moved onto those plans." })),
      group("Paused accounts", "When a trial ends without a free allowance, the account pauses: its owner can sign in and read mail, but not send.", [
        field({ label: "Days they can still read mail", name: "pause_grace_days", type: "number", min: "0", max: "365", step: "1", required: true,
          value: String(s.pause_grace_days), hint: "After this, reading stops and new mail is refused for now, so senders retry later." }),
        field({ label: "Upgrade link", name: "upgrade_url", type: "url", value: s.upgrade_url ?? "", placeholder: "https://",
          hint: "The banner's Upgrade button. ?tenant= and the account's ID are added. Leave empty to show no button." }),
        field({ label: "Delete after days", name: "delete_paused_days", type: "number", min: "31", max: "3650", step: "1", value: s.delete_paused_days == null ? "" : String(s.delete_paused_days),
          hint: "Counted from the pause. Owners are emailed 30, 7 and 1 day before, and upgrading cancels it. Leave empty to keep paused accounts forever." })]),
      group("Sending holds", hosted
        ? "Holds an account's sending when too many of its recipients in the last 7 days bounce or complain. Receiving and reading keep working, and the owner is emailed. You release it on the tenant's page."
        : "Holds only run when FAY_MODE=saas.", [
        server.platform_sending?.provider === "resend" && s.hold_bounce_percent == null && s.hold_complaint_percent == null
          && h("p", { class: "notice notice-warn", role: "status" }, "You send through Resend, which counts every tenant against your one account. Set a bounce or complaint hold: holds are your only protection. Settings cannot be saved without one."),
        field({ label: "Hold at hard bounces, %", name: "hold_bounce_percent", type: "number", min: "0.01", max: "100", step: "0.01",
          value: s.hold_bounce_percent == null ? "" : String(s.hold_bounce_percent), hint: "Holds normal mail; urgent sends, such as sign-in codes, go on. At twice this rate and 20 bounces, everything is held. Leave empty for no bounce check." }),
        field({ label: "Hold at spam complaints, %", name: "hold_complaint_percent", type: "number", min: "0.001", max: "100", step: "0.001",
          value: s.hold_complaint_percent == null ? "" : String(s.hold_complaint_percent), hint: "Leave empty for no complaint check." }),
        field({ label: "Recipients before checking", name: "hold_min_recipients", type: "number", min: "1", step: "1", required: true,
          value: String(s.hold_min_recipients), hint: "Fewer recipients than this in 7 days never cause a hold." }),
        field({ label: "Complaints before checking", name: "hold_min_complaints", type: "number", min: "1", max: "1000", step: "1", required: true,
          value: String(s.hold_min_complaints) }),
        field({ label: "Alert address", name: "alert_email", type: "email", value: s.alert_email ?? "",
          hint: "Told about every automatic hold, and daily while all accounts together are above your bounce limit. Needs the system send key." })]),
      group("Budget packs", "Accounts on the Custom plan can let the service add a pack at the monthly recipient limit or when storage is full, up to a monthly cap their owner agrees to. FayMail records each pack for your billing; it never charges.", [
        toggle("packs_enabled", "Offer budget packs", "Off until you turn it on. Billing reads the packs from /v1/platform/packs.", s.packs_enabled),
        field({ label: "Recipients in a pack", name: "pack_recipients", type: "number", min: "1", max: "10000000", step: "1", required: true, value: String(s.pack_recipients) }),
        field({ label: "Recipients pack price", name: "pack_recipients_price", maxlength: "40", value: s.pack_recipients_price ?? "", placeholder: "$5",
          hint: "Shown to owners as written. Leave empty to say only that you set the price." }),
        field({ label: "Storage in a pack, MB", name: "pack_storage_mb", type: "number", min: "1", max: "1048576", step: "any", required: true, value: toMb(s.pack_storage_bytes) }),
        field({ label: "Storage pack price", name: "pack_storage_price", maxlength: "40", value: s.pack_storage_price ?? "", placeholder: "$2 a month" }),
        field({ label: "Who can turn packs on", name: "packs_role", value: s.packs_role, options: [["owner", "The account's owner"], ["admin", "Any admin of the account"]] }),
        field({ label: "Note after the consent sentence", name: "packs_note", rows: 2, maxlength: "300", value: s.packs_note ?? "",
          hint: "For example where your terms are. Owners agree to the sentence with this note." })]),
      group("Importing mail", "Owners can copy mail from Gmail, Yahoo, iCloud and other providers with an app password. The server also needs FAY_IMPORTS=on and the import worker.", [
        toggle("imports_enabled", "Allow imports from other providers", "Off until you turn it on. Passwords are stored encrypted and deleted when an import ends, at the latest after 30 days.", s.imports_enabled)]),
      group("New accounts", "Limits how much a new account can send while it builds a record.", [
        field({ label: "Ramp-up days", name: "ramp_days", type: "number", min: "1", max: "365", step: "1",
          value: s.ramp_days == null ? "" : String(s.ramp_days), hint: "For accounts made after you turn it on, counted from when each was made. Leave empty for no ramp." }),
        field({ label: "First week's daily limit", name: "ramp_daily_recipients", type: "number", min: "1", step: "1", required: true,
          value: String(s.ramp_daily_recipients), hint: "Doubles every week of the ramp. The plan's daily limit still applies when it is lower." })]))],
    save: async (v) => {
      const body = { trial_days: Number(v.trial_days), free_enabled: v.free_enabled === "on", send_only_addresses: Number(v.send_only_addresses),
        pause_grace_days: Number(v.pause_grace_days), upgrade_url: v.upgrade_url.trim() || null,
        delete_paused_days: v.delete_paused_days === "" ? null : Number(v.delete_paused_days),
        hold_bounce_percent: v.hold_bounce_percent === "" ? null : Number(v.hold_bounce_percent),
        hold_complaint_percent: v.hold_complaint_percent === "" ? null : Number(v.hold_complaint_percent),
        hold_min_recipients: Number(v.hold_min_recipients), hold_min_complaints: Number(v.hold_min_complaints),
        alert_email: v.alert_email.trim() || null, ramp_days: v.ramp_days === "" ? null : Number(v.ramp_days),
        ramp_daily_recipients: Number(v.ramp_daily_recipients),
        packs_enabled: v.packs_enabled === "on", pack_recipients: Number(v.pack_recipients),
        pack_recipients_price: v.pack_recipients_price.trim() || null, pack_storage_bytes: v.pack_storage_mb === toMb(s.pack_storage_bytes) ? s.pack_storage_bytes : Math.round(Number(v.pack_storage_mb) * MB),
        pack_storage_price: v.pack_storage_price.trim() || null, packs_role: v.packs_role, packs_note: v.packs_note.trim() || null,
        imports_enabled: v.imports_enabled === "on" };
      if (hosted) body.signups_open = v.signups_open === "on";
      for (const p of ["trial", "free"]) Object.assign(body, {
        [p + "_quota_bytes"]: Math.round(Number(v[p + "_mb"]) * MB), [p + "_daily_recipients"]: Number(v[p + "_daily_recipients"]),
        [p + "_mailboxes"]: Number(v[p + "_mailboxes"]), [p + "_domains"]: Number(v[p + "_domains"]),
        [p + "_monthly_recipients"]: v[p + "_monthly_recipients"] === "" ? null : Number(v[p + "_monthly_recipients"]) });
      await request(key, "PUT", "platform/settings", { body });
      toast("Settings saved");
      reload();
    } }),
    h("p", { class: "hint mt-8" }, "Last changed ", when(s.updated_at, true), ". Changes apply to new trials and plan moves, not to accounts already on a plan."),
    hosted && h("div", { class: "mt-12" }, productPage(key, s, reload))) };
}

export const platformViews = { overview, tenants, settings };
