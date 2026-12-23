// Auto-forward: the section on a mailbox's page and the operator's parts.
import { badge, button, confirm, field, form, h, on, request, section, toast, when } from "./ui.js";

const STATES = { active: ["Active", "good"], asked: ["Waiting for confirmation", "info"], paused: ["Paused", "warn"], stopped: ["Stopped", ""] };

function explain(t) {
  if (t.state === "active") return t.inside ? "In this account, so it gets mail directly." : ["Confirmed ", on(t.confirmed_at), "."];
  if (t.state === "asked") return t.expired ? "The link was not used within 7 days." : ["Asked ", when(t.asked_at), ". Nothing is forwarded until someone there confirms."];
  if (t.state === "stopped") return t.reason === "blocked" ? "The recipient asked never to be asked again." : "The recipient stopped it.";
  return { bounced: "A message bounced. Resume it if the address works again.", complained: "The recipient marked a message as spam. They must confirm again.",
    operator: "Whoever runs this server switched off forwarding outside the account." }[t.reason] ?? "Nothing is forwarded at the moment.";
}

const OFF = {
  operator: "Addresses outside this account are switched off on this server. Forwarding passes on spam too, and that harms delivery for everyone who sends from here. Whoever runs the server can allow it for your account.",
  public_url: "Addresses outside this account need a confirmation link, and this server has no public address for it yet. Whoever runs it can set FAY_PUBLIC_URL.",
  edge_hostname: "Addresses outside this account need the sender checks of incoming mail, which are not set up on this server. Whoever runs it can set FAY_EDGE_HOSTNAME.",
};

const KEPT = {
  not_authenticated: "Failed the sender checks (SPF, DKIM, DMARC)", unchecked: "Arrived without sender checks", spam: "Marked as spam on arrival",
  loop: "Had been forwarded before", bounce: "Bounces and other automatic reports", catch_all: "Sent to a made-up address (catch-all)",
  unreadable: "Not a readable message", deleted: "Deleted or changed before it was forwarded", too_late: "Waited longer than a day",
  forward_stopped: "The address had been stopped or paused", switched_off: "The address or the mailbox was switched off",
  operator: "Forwarding outside the account is off", recipient_suppressed: "The address is blocked under Sending", bounced: "Bounced",
};

/** What the API says about a mailbox. Null when it cannot be read. */
export const forwarding = (box, { call }) => call("GET", `/mailboxes/${box.mailbox_id}/forwarding`);

export function forwardSection(box, f, { change }) {
  const path = `/mailboxes/${box.mailbox_id}/forwarding`;
  const resume = (t) => t.state === "active" || t.inside || (t.state === "asked" && !t.expired) || t.reason === "operator" || !f.outside.available ? null
    : t.reason === "bounced" ? button("Resume", () => change("Forwarding resumed", "POST", `/forwarding/${t.target_id}/again`, {}))
    : button("Ask again", () => change("Confirmation sent", "POST", `/forwarding/${t.target_id}/again`, {}));
  const outside = f.targets.some((t) => !t.inside);
  const kept = Object.entries(f.not_forwarded);
  const row = (t) => h("li", { class: "flex flex-wrap items-center gap-3 py-3" },
    h("div", { class: "min-w-0 flex-1 basis-64 space-y-1" },
      h("div", { class: "flex flex-wrap items-center gap-2" }, h("span", { class: "font-medium wrap-anywhere" }, t.address),
        badge(...(t.expired ? ["Link expired", "warn"] : STATES[t.state]))),
      h("p", { class: "hint" }, explain(t))),
    h("div", { class: "flex gap-2" }, resume(t), button("Remove", async () => {
      if (await confirm({ title: `Stop forwarding to ${t.address}?`, text: "New mail is no longer sent there. Mail in this mailbox stays.", action: "Remove", danger: true }))
        await change("Address removed", "DELETE", "/forwarding/" + t.target_id);
    })));
  return section("Forwarding", "New mail that arrives here also goes to these addresses. Mail that is already here is not forwarded.",
    f.targets.length > 0 && h("ul", { class: "max-w-2xl divide-y divide-line border-y border-line" }, f.targets.map(row)),
    f.targets.length > 0 && h("div", { class: "max-w-2xl space-y-3" },
      h("p", {}, f.keep ? "A copy of forwarded mail stays in this mailbox." : "Forwarded mail moves to Trash here once every address has it. Mail that could not be forwarded stays."),
      f.keep ? button("Stop keeping a copy", async () => {
        if (await confirm({ title: "Stop keeping a copy?", action: "Stop keeping a copy",
          text: "From now on, new mail moves to Trash here once every address has it. Mail that is already here stays. The account's owner is told by email." }))
          await change("Copies are no longer kept", "PUT", path, { keep: false });
      }) : button("Keep a copy", () => change("Copies are kept", "PUT", path, { keep: true }), "btn-primary")),
    outside && h("p", { class: "hint max-w-2xl" }, `${f.sent_today.toLocaleString()} of ${f.daily_limit.toLocaleString()} forwarded outside this account in the last 24 hours`,
      f.waiting > 0 && `, ${f.waiting.toLocaleString()} waiting`, ". These count toward the account's sending limits."),
    kept.length > 0 && h("details", { class: "max-w-2xl space-y-2" },
      h("summary", { class: "text-accent" }, `${kept.reduce((n, [, c]) => n + c, 0).toLocaleString()} not forwarded in the last 7 days`),
      h("ul", { class: "space-y-1" }, kept.sort((a, b) => b[1] - a[1]).map(([why, n]) => h("li", { class: "flex justify-between gap-4" },
        h("span", {}, KEPT[why] ?? "The message could not be sent"), h("span", { class: "tabular-nums" }, n.toLocaleString())))),
      h("p", { class: "hint" }, "They stay in this mailbox.")),
    !f.outside.available && h("p", { class: "notice max-w-2xl" }, OFF[f.outside.reason]),
    f.targets.length >= f.max_targets ? h("p", { class: "text-muted" }, `A mailbox can forward to ${f.max_targets} addresses. Remove one to add another.`)
      : form({ action: "Add address",
        fields: [field({ label: "Forward to", name: "address", type: "email", required: true, maxlength: "254", autocomplete: "off", spellcheck: "false",
          hint: f.outside.available ? "Mailboxes of this account get mail at once. Any other address is emailed a link and gets nothing until it confirms."
            : "A mailbox of this account." })],
        save: ({ address }) => change("Address added", "POST", path + "/targets", { address: address.trim() }) }));
}

/** On a tenant's page: may it forward to addresses outside its account? */
export function outsideSwitch(t, allowed, { call, reload }) {
  const set = async (outside) => {
    await call("PUT", `/tenants/${t.tenant_id}/forwarding`, { outside });
    toast(outside ? "Forwarding outside the account allowed" : "Forwarding outside the account switched off");
    reload();
  };
  return allowed
    ? section("Forwarding outside the account", "Its mailboxes may forward to any address that confirms. Forwarded spam counts against the sending provider.",
      button("Switch off", async () => {
        if (await confirm({ title: `Switch off outside forwarding for ${t.name}?`, text: "Its outside addresses are paused at once, including mail already queued. Allowing it again resumes them.", action: "Switch off", danger: true }))
          await set(false);
      }, "btn-danger"))
    : section("Forwarding outside the account", "Off. Its mailboxes can forward to each other only. Allow it for accounts whose mail you trust: forwarded spam counts against the sending provider.",
      button("Allow", () => set(true)));
}

/** In the platform settings: addresses that chose "Never ask me again". */
export function declinedSection(key, list, reload) {
  return section("Addresses that declined forwarding", "They chose never to be asked again, by any account on this server. Take one off only when the person asks you to.",
    list.length ? h("ul", { class: "max-w-2xl divide-y divide-line border-y border-line" }, list.map((d) => h("li", { class: "flex flex-wrap items-center gap-3 py-2.5" },
      h("span", { class: "min-w-0 flex-1 wrap-anywhere" }, d.address), h("span", { class: "text-muted" }, on(d.created_at)),
      button("Take off", async () => {
        if (!await confirm({ title: `Take ${d.address} off the list?`, text: "Accounts can ask this address again. It gets nothing until it confirms.", action: "Take off" })) return;
        await request(key, "DELETE", "platform/forwarding/declined/" + encodeURIComponent(d.address));
        toast("Address taken off the list");
        reload();
      })))) : h("p", { class: "text-muted" }, "None."));
}
