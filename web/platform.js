// The platform console: every tenant's plan and limits, and sign-up settings.
// Platform keys reach no mail and no tenant settings beyond these.
import { badge, bytes, confirm, field, form, h, page, request, section, table, toast, when } from "./ui.js";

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
  if (!t.plan) return badge("Self-managed");
  return badge(PLANS[t.plan], t.plan === "trial" ? "info" : t.plan === "custom" ? "good" : "");
}

async function tenants(key, [id], { reload, info }) {
  const call = (method, path, body) => request(key, method, "platform" + path, body && { body });
  const { tenants: all } = await call("GET", "/tenants");
  const base = `#/platform/${key.key_id}/tenants`;
  const chosen = id && all.find((t) => t.tenant_id === id);
  if (chosen) return tenant(chosen, call, base, reload);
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
      h("div", { class: "space-y-1" }, planBadge(t), t.plan === "trial" && h("div", { class: "hint" }, "Ends ", when(t.trial_ends_at))),
      of(t.used_bytes, t.quota_bytes, bytes), of(t.sent_today, t.daily_recipients),
      of(t.mailboxes, t.max_mailboxes), when(t.created_at)]), "No tenants yet.")) };
}

function tenant(t, call, base, reload) {
  const save = async (changes, done) => {
    await call("PUT", "/tenants/" + t.tenant_id, changes);
    toast(done);
    reload();
  };
  const trialEnd = field({ label: "Trial ends", name: "trial_ends_at", type: "datetime-local", value: t.trial_ends_at ? local(t.trial_ends_at) : "",
    hint: "In your local time. The account moves to the free allowance, or is suspended if free accounts are off, within a minute of this time." });
  trialEnd.hidden = t.plan !== "trial";
  const limits = [
    field({ label: "Storage in MB", name: "mb", type: "number", min: "0.01", step: "any", required: true, value: toMb(t.quota_bytes) }),
    field({ label: "Recipients per day", name: "daily", type: "number", min: "0", step: "1", required: true, value: String(t.daily_recipients) }),
    field({ label: "Mailboxes", name: "mailboxes", type: "number", min: "0", step: "1", value: t.max_mailboxes == null ? "" : String(t.max_mailboxes), hint: "Leave empty for no limit." }),
    field({ label: "Domains", name: "domains", type: "number", min: "0", step: "1", value: t.max_domains == null ? "" : String(t.max_domains), hint: "Leave empty for no limit." }),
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
        save: async ({ plan: next, trial_ends_at, mb, daily, mailboxes, domains }) => {
          const changes = {};
          if (next && next !== t.plan) changes.plan = next;
          // A new trial or free plan brings its own allowance.
          if (!["trial", "free"].includes(changes.plan)) Object.assign(changes, {
            quota_bytes: Math.round(Number(mb) * MB), daily_recipients: Number(daily),
            max_mailboxes: count(mailboxes), max_domains: count(domains) });
          if ((changes.plan ?? t.plan) === "trial" && !changes.plan && trial_ends_at) changes.trial_ends_at = new Date(trial_ends_at).toISOString();
          await save(changes, "Tenant saved");
        } })),
    t.suspended_at
      ? section("Suspended", ["Since ", when(t.suspended_at, true), ". Mail still arrives within the storage limit, but its keys, sessions and IMAP do not work."],
        h("button", { class: "btn btn-primary", onclick: () => save({ suspended: false }, "Suspension lifted").catch((e) => toast(e.message)) }, "Lift suspension"))
      : section("Suspend this tenant", "Its keys, dashboard sessions and IMAP stop working at once. Mail keeps arriving within the storage limit.",
        h("button", { class: "btn btn-danger", onclick: async () => {
          if (await confirm({ title: `Suspend ${t.name}?`, text: "Everyone using this tenant loses access until you lift the suspension.", action: "Suspend tenant", danger: true }))
            save({ suspended: true }, "Tenant suspended").catch((e) => toast(e.message));
        } }, "Suspend tenant"))) };
}

function allowance(prefix, s) {
  return [
    field({ label: "Storage in MB", name: prefix + "_mb", type: "number", min: "0.01", step: "any", required: true, value: toMb(s[prefix + "_quota_bytes"]) }),
    field({ label: "Recipients per day", name: prefix + "_daily_recipients", type: "number", min: "0", step: "1", required: true, value: String(s[prefix + "_daily_recipients"]) }),
    field({ label: "Mailboxes", name: prefix + "_mailboxes", type: "number", min: "0", step: "1", required: true, value: String(s[prefix + "_mailboxes"]) }),
    field({ label: "Domains", name: prefix + "_domains", type: "number", min: "0", step: "1", required: true, value: String(s[prefix + "_domains"]) }),
  ];
}

function toggle(name, label, text, checked) {
  return h("label", { class: "flex items-start gap-3" },
    h("input", { type: "checkbox", name, value: "on", checked, class: "mt-1 shrink-0" }),
    h("span", {}, h("span", { class: "block font-medium" }, label), h("span", { class: "text-muted" }, text)));
}

async function settings(key, _, { reload, info }) {
  const s = await request(key, "GET", "platform/settings");
  const hosted = info.mode === "saas";
  const group = (title, text, fields) => h("fieldset", { class: "space-y-4" },
    h("legend", { class: "mb-1 text-base font-semibold" }, title), text && h("p", { class: "text-muted" }, text), fields);
  return { node: page("Platform settings",
    !hosted && h("p", { class: "notice mb-8 max-w-2xl" }, "This server runs self-hosted, so sign-up is off. Set FAY_MODE=saas to show the product page and let people sign up. The allowances below still apply when you put a tenant on Trial or Free."),
    form({ action: "Save settings", wide: true, fields: [h("div", { class: "grid max-w-3xl gap-10 md:grid-cols-2" },
      hosted && h("div", { class: "md:col-span-2" }, toggle("signups_open", "Allow sign-up", "Anyone with an email address can create an account from the product page.", s.signups_open)),
      group("Trial", "New accounts start here.", [
        field({ label: "Length in days", name: "trial_days", type: "number", min: "0", max: "365", step: "1", required: true, value: String(s.trial_days),
          hint: "0 skips the trial, so new accounts start on the free allowance." }),
        ...allowance("trial", s)]),
      group("Free", "Where accounts go when their trial ends.", [
        toggle("free_enabled", "Offer a free allowance", "When off, accounts are suspended at the end of their trial.", s.free_enabled),
        ...allowance("free", s)]))],
    save: async (v) => {
      const body = { trial_days: Number(v.trial_days), free_enabled: v.free_enabled === "on" };
      if (hosted) body.signups_open = v.signups_open === "on";
      for (const p of ["trial", "free"]) Object.assign(body, {
        [p + "_quota_bytes"]: Math.round(Number(v[p + "_mb"]) * MB), [p + "_daily_recipients"]: Number(v[p + "_daily_recipients"]),
        [p + "_mailboxes"]: Number(v[p + "_mailboxes"]), [p + "_domains"]: Number(v[p + "_domains"]) });
      await request(key, "PUT", "platform/settings", { body });
      toast("Settings saved");
      reload();
    } }),
    h("p", { class: "hint mt-8" }, "Last changed ", when(s.updated_at, true), ". Changes apply to new trials and plan moves, not to accounts already on a plan.")) };
}

export const platformViews = { tenants, settings };
