// Shared building blocks. Text always goes through text nodes.

const trusted = globalThis.trustedTypes?.createPolicy("faymail", {
  createHTML: (html) => html,
  createScriptURL: (url) => {
    if (url !== "/sw.js") throw new TypeError("unexpected script");
    return url;
  },
});
/** Only for the `html` field of a message, which the server has sanitized. */
export const mailHtml = (html) => trusted ? trusted.createHTML(html) : html;
export const workerUrl = () => trusted ? trusted.createScriptURL("/sw.js") : "/sw.js";

function fill(node, props, children) {
  for (const [name, value] of Object.entries(props ?? {})) {
    if (value == null || value === false) continue;
    if (name.startsWith("on")) node.addEventListener(name.slice(2), value);
    else if (name === "value" || name === "checked") node[name] = value;
    else node.setAttribute(name === "class" ? "class" : name, value === true ? "" : value);
  }
  node.append(...children.flat(3).filter((c) => c != null && c !== false));
  return node;
}
export const h = (tag, props, ...children) => fill(document.createElement(tag), props, children);

const PATHS = {
  home: "M4 11l8-7 8 7v9h-5v-6H9v6H4z",
  globe: "M12 3a9 9 0 100 18 9 9 0 000-18zM3 12h18M12 3c5 5 5 13 0 18M12 3c-5 5-5 13 0 18",
  box: "M3 13l3-8h12l3 8v6H3zM3 13h5l2 3h4l2-3h5",
  key: "M12 15.5a4 4 0 11-8 0 4 4 0 018 0zM10.8 12.7L19 4.5M15.5 8l3 3",
  send: "M21 3L10 14M21 3l-7 18-4-7-7-4z",
  bell: "M6 16V10a6 6 0 0112 0v6l2 2H4zM10 21h4",
  list: "M8 6h12M8 12h12M8 18h12M4 6h.01M4 12h.01M4 18h.01",
  edit: "M4 20h4L19 9l-4-4L4 16zM13 7l4 4",
  clip: "M20 11l-8.5 8.5a5 5 0 01-7-7L13 4a3.3 3.3 0 014.7 4.7L9.5 17A1.7 1.7 0 017 14.5L14.5 7",
  back: "M19 12H5M11 6l-6 6 6 6",
  menu: "M4 7h16M4 12h16M4 17h16",
  out: "M10 4H5v16h5M14 8l4 4-4 4M18 12H9",
  plus: "M12 5v14M5 12h14",
  copy: "M9 9h11v11H9zM5 15H4V4h11v1",
  down: "M12 4v11M7 11l5 5 5-5M5 20h14",
  sync: "M20 11a8 8 0 00-14-4L4 9M4 4v5h5M4 13a8 8 0 0014 4l2-2M20 20v-5h-5",
  server: "M4 4h16v6H4zM4 14h16v6H4zM8 7h.01M8 17h.01",
  users: "M9 11a4 4 0 100-8 4 4 0 000 8zM2 21v-1a6 6 0 0112 0v1M16 3.5a4 4 0 010 7M22 21v-1a6 6 0 00-4-5.6",
  user: "M12 12a4 4 0 100-8 4 4 0 000 8zM5 21v-1a7 7 0 0114 0v1",
  folder: "M3 6h6l2 2h10v11H3z",
  archive: "M3 4h18v4H3zM5 8v12h14V8M10 12h4",
  trash: "M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3",
  draft: "M6 3h9l4 4v14H6zM14 3v5h5",
  junk: "M12 3a9 9 0 100 18 9 9 0 000-18zM5.6 5.6l12.8 12.8",
  move: "M3 6h6l2 2h10v11H3zM10 13.5h6M13 10.5l3 3-3 3",
  unread: "M3 6h18v12H3zM3 7l9 6 9-6",
  log: "M12 3a9 9 0 100 18 9 9 0 000-18zM12 7v5l3 3",
  chevron: "M6 9l6 6 6-6",
};
export function icon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  const path = document.createElementNS(ns, "path");
  const set = (node, attrs) => Object.entries(attrs).forEach(([k, v]) => node.setAttribute(k, v));
  set(svg, { viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", "stroke-width": "1.8",
    "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true", class: "size-4 shrink-0" });
  set(path, { d: PATHS[name] });
  svg.append(path);
  return svg;
}

const ERRORS = {
  account_suspended: "This account is suspended. Mail still arrives, but nothing else works until the service lifts the suspension.",
  account_paused: "This account is paused, so this is not available. Upgrade to get it back. Nothing is deleted.",
  already_exists: "That already exists.",
  folder_exists: "A folder with this name exists.",
  invalid_folder_name: "Use a name without * or %. The INBOX cannot hold folders.",
  too_many_folders: "This mailbox has as many folders as it can hold.",
  special_folder: "Sent, Drafts, Archive, Junk and Trash cannot be renamed or deleted.",
  folder_has_folders: "Delete the folders inside it first.",
  folder_inside_itself: "A folder cannot go inside itself.",
  folder_name_too_long: "That name is too long for the folders inside it.",
  imports_off: "This server does not import mail from other providers.",
  import_running: "This mailbox already has an import running. Finish or cancel it first.",
  too_many_imports: "This account is running as many imports as it may at once. Finish one first.",
  import_ended: "This import has ended and its app password was deleted. Start a new import to bring more mail over.",
  import_is_upload: "This import copies an uploaded file, so it has no app password or last check.",
  upload_too_large: "This file is larger than this server accepts. Export fewer labels or folders at a time.",
  uploads_full: "This server is busy with other uploads right now. Try again in a few hours.",
  piece_damaged: "Part of the file arrived damaged. Try the upload again.",
  upload_not_receiving: "This upload is not taking pieces any more. Start it again from the mailbox's page.",
  upload_incomplete: "Part of the file has not arrived yet. Choose the same file to carry on.",
  upload_not_ready: "FayMail is still reading the file. Wait until its folders are listed.",
  upload_deleted: "The uploaded file was deleted. Upload it again to start over.",
  storage_unavailable: "Storage is not answering right now. Try again shortly.",
  import_preset_unavailable: "That provider cannot be used with an app password yet.",
  import_checks_limited: "Too many sign-in attempts this hour. Wait a while, then try again.",
  import_message_unavailable: "The old server did not hand this message over. Try again later, or open it in the old provider.",
  outside_forwarding_off: "Forwarding to addresses outside this account is switched off. Whoever runs this server can allow it for your account.",
  forwarding_unavailable: "Forwarding outside this account is not set up on this server yet. Ask whoever runs it.",
  forwarding_loop: "That mailbox already forwards here, so mail would go round in a circle.",
  address_declined: "That address asked never to be asked again. Only whoever runs this server can change that, when the person asks for it.",
  asked_today: (r) => `We asked that address in the last 24 hours. ${r.confirm_first
    ? "Once it confirms, you can add it here right away. Otherwise try" : "Try"} again after ${moment(r.again_at)}.`,
  too_many_confirmations: (r) => `This account sent as many confirmation emails as it may in 24 hours. Try again after ${moment(r.again_at)}.`,
  too_many_targets: "This mailbox forwards to as many addresses as it can. Remove one first.",
  no_such_mailbox: "No mailbox in this account receives mail at that address.",
  already_active: "Forwarding to that address is already on.",
  folder_not_found: "That folder no longer exists.",
  not_in_trash: "Move the message to Trash first.",
  address_taken: "A mailbox or alias already uses that address.",
  invalid_range: "Choose at most 92 days, with the first day before the last.",
  invalid_send_at: "Choose a time from now up to 30 days ahead.",
  send_not_waiting: "This message is no longer waiting, so it cannot be cancelled.",
  mailbox_sends_only: "That mailbox only sends, so it cannot take mail for other addresses.",
  send_only_mailbox: "This address only sends. It has no inbox, storage or mail apps, and takes send keys only.",
  imap_not_enabled: "IMAP is not offered on this server. An operator can turn it on with FAY_ACCESS=api,imap.",
  link_expired: "This link has expired or was already used. Ask for a new one.",
  managed_by_platform: "Your plan sets this limit. Ask the service for a change.",
  managed_by_operator: "The service manages this setting. Ask the service for a change.",
  plan_limit_reached: "Your plan does not allow more of these. Ask the service for a higher limit.",
  signups_closed: "Sign-ups are closed right now.",
  invite_refused: "This invite does not work for that address, or it is no longer valid.",
  system_mail_unavailable: "This server cannot send email right now. Try again later.",
  too_many_links: "Too many links were requested. Try again in an hour.",
  wrong_password: "Wrong email or password.",
  holds_required_with_resend: "You send through Resend, so set a bounce or complaint hold before saving.",
  not_your_password: "That is not your password.",
  owner_only: "Only the account owner can change this.",
  consent_required: "Tick the box to agree before turning packs on.",
  packs_unavailable: "Budget packs are not offered for this account.",
  passwords_differ: "The passwords don't match.",
  account_locked: "Too many wrong passwords. This sign-in is locked for 15 minutes. You can reset the password meanwhile.",
  too_many_attempts: "Too many sign-in attempts from this network. Try again in an hour.",
  no_access: "This sign-in has no account to open any more. Ask an admin to add you again.",
  password_too_short: "Use at least 12 characters.",
  password_invalid: "Use at most 128 characters, without line breaks.",
  password_has_email: "Don't use your email address in the password.",
  password_too_common: "That password is too common. Choose another one; a few unrelated words work well.",
  reset_unavailable: "Password reset is not set up on this server. Ask its operator to send you a new link.",
  recovery_is_sign_in: "Use a different address from the sign-in, somewhere you can read mail if this one is lost.",
  not_a_person: "This session comes from a pasted key, which has no account settings. Sign in with your email to change them.",
  cannot_remove_self: "You cannot remove yourself. Ask another admin.",
  key_sign_in_off: "Signing in with a key is turned off on this server. Sign in with your email and password.",
  wrong_code: "That code is not right. Check the latest email, or use a backup code.",
  code_expired: "That code has expired or was tried too often. Go back and sign in again to get a new one.",
  two_factor_off: "Two-step sign-in is off, so there are no backup codes to replace.",
  signs_in_elsewhere: "They also sign in to other accounts on this server, so only the server's operator can turn off their two-step sign-in.",
  attachment_backlog_full: "Too many attachments are still waiting to be sent. Wait for earlier messages, or ask an admin to settle those marked unknown.",
  content_too_large: "The message is too large. The limits are 1 MB of text and 10 MB of attachments.",
  daily_recipient_limit: "This tenant has reached its daily recipient limit. It resets at midnight UTC.",
  monthly_recipient_limit: "This tenant has reached its monthly recipient limit. It resets on the first of the month, UTC.",
  destination_revoked: "The destination was removed or notifications are off for this mailbox. Set it up again before replaying.",
  dns_unavailable: "The DNS lookup failed. Try again shortly.",
  domain_not_verified: "Verify this domain before adding mailboxes to it.",
  idempotency_key_reused: "An earlier version of this message was already queued. Check Sent first. Press Send again to send this version as a separate message.",
  insufficient_scope: "This key does not allow that.",
  invalid_key: "That key is not valid. It may be mistyped, expired or revoked.",
  invalid_request: "Some of these values are not valid. Check them and try again.",
  mail_storage_unavailable: "The stored message cannot be read right now. Try again shortly.",
  not_found: "That no longer exists.",
  notification_not_replayable: "Only notifications that gave up or were cancelled can be replayed.",
  outcome_already_known: "This message already has a final outcome.",
  push_not_configured: "Push is not set up on this server. An operator needs to set FAY_VAPID_SUBJECT.",
  rate_limited: "Too many requests from this network. Wait a minute and try again.",
  recipient_suppressed: "A recipient is blocked because of an earlier bounce, complaint or admin decision.",
  relay_not_configured: "This tenant has no sending provider yet. An admin can add one under Sending.",
  subscription_limit: "This mailbox already notifies 20 devices. Remove one first.",
  too_many_uploads: "Several large messages are being uploaded right now. Try again in a minute.",
  txt_not_found: "The TXT record is not visible yet. DNS changes can take a while to spread.",
  webhook_url_not_allowed: "Use a public https:// address with a hostname, on the standard port.",
};
const moment = (value) => when(value).textContent;
export class ApiError extends Error {
  constructor(status, code, body) {
    super((typeof ERRORS[code] === "function" ? ERRORS[code](body) : ERRORS[code]) ?? body?.message ?? (status === 0 ? "FayMail did not respond. Check your connection and try again."
      : status === 422 ? ERRORS.invalid_request : "Something went wrong on the server. Try again shortly."));
    Object.assign(this, { status, code, body });
  }
}

export const session = { keys: [], onEnd: () => {} };

/** Call the API as one signed-in key. */
export async function request(key, method, path, { body, headers, raw } = {}) {
  let res;
  try {
    res = await fetch("/v1/" + path, {
      method,
      credentials: "same-origin",
      headers: { "X-FayMail-Key": key?.key_id ?? "none", ...(body && { "Content-Type": "application/json" }), ...headers },
      body: body && JSON.stringify(body),
    });
  } catch {
    throw new ApiError(0);
  }
  if (res.ok) return raw ? res.blob() : res.json();
  const reply = await res.json().catch(() => undefined);
  if (res.status === 401 && key) session.onEnd(key);
  throw new ApiError(res.status, reply?.error, reply);
}

export function toast(text) {
  const node = h("div", { class: "toast" }, text);
  document.getElementById("toasts").replaceChildren(node);
  setTimeout(() => node.remove(), 5000);
}

/** Ask before something that is hard to undo. Resolves to true or false. `extra` adds a choice. */
export function confirm({ title, text, action, danger, extra }) {
  return new Promise((resolve) => {
    const box = h("dialog", { class: "box", "aria-labelledby": "confirm-title" },
      h("h2", { id: "confirm-title" }, title),
      h("p", { class: "mt-2 text-muted" }, text), extra,
      h("div", { class: "mt-5 flex justify-end gap-2" },
        h("button", { class: "btn", onclick: () => box.close() }, "Cancel"),
        h("button", { class: "btn " + (danger ? "btn-danger" : "btn-primary"), onclick: () => box.close("yes") }, action)));
    box.addEventListener("close", () => { box.remove(); resolve(box.returnValue === "yes"); });
    document.body.append(box);
    box.showModal();
  });
}

/** Whether a sidebar section is folded. Kept in this browser only. */
export function folded(id, value) {
  try {
    if (value === undefined) return localStorage.getItem("fold:" + id) === "1";
    if (value) localStorage.setItem("fold:" + id, "1"); else localStorage.removeItem("fold:" + id);
  } catch {
    // Private windows may refuse storage. Sections then start open.
  }
  return false;
}

/** A heading that folds what follows it. `open` wins over a remembered fold. */
export function disclosure(id, label, children, { open = false, kind = "heading", extra } = {}) {
  const shut = !open && folded(id) !== (kind !== "heading");
  const body = h("div", { id: "fold-" + id, hidden: shut }, children);
  const chevron = icon("chevron");
  chevron.classList.toggle("-rotate-90", shut);
  const toggle = h("button", { type: "button", "aria-expanded": String(!shut), "aria-controls": "fold-" + id,
    class: kind === "heading"
      ? "flex w-full items-center gap-1 rounded px-2.5 text-left text-[13px] font-medium text-muted hover:text-ink"
      : "nav w-full text-left text-muted",
    onclick: () => {
      const opening = body.hidden;
      body.hidden = !opening;
      toggle.setAttribute("aria-expanded", String(opening));
      chevron.classList.toggle("-rotate-90", !opening);
      // Headings remember folding; folder lists remember opening.
      folded(id, kind === "heading" ? !opening : opening);
    } }, ...(kind === "heading" ? [h("span", { class: "min-w-0 flex-1 truncate", title: label }, label), chevron] : [chevron, h("span", { class: "min-w-0 flex-1 truncate" }, label), extra]));
  return [kind === "heading" ? h("h2", { class: "mb-1" }, toggle) : toggle, body];
}

/** Asks for one line of text. `save` gets it; its errors show in the dialog. */
export function ask({ title, label, hint, value = "", action, save }) {
  return new Promise((resolve) => {
    const box = h("dialog", { class: "box", "aria-labelledby": "ask-title" }, h("h2", { id: "ask-title", class: "mb-4" }, title));
    box.append(form({ wide: true, action,
      fields: [field({ label, hint, name: "value", value, required: true, maxlength: "200", autocomplete: "off" })],
      extra: h("button", { type: "button", class: "btn", onclick: () => box.close() }, "Cancel"),
      save: async ({ value }) => {
        await save(value.trim());
        box.close("yes");
      } }));
    box.addEventListener("close", () => { box.remove(); resolve(box.returnValue === "yes"); });
    document.body.append(box);
    box.showModal();
  });
}

/** Run an action from a button, showing progress and any error. */
export async function busy(button, work) {
  button.disabled = true;
  button.setAttribute("aria-busy", "true");
  try {
    return await work();
  } catch (e) {
    if (!(e instanceof ApiError)) console.error(e);
    toast(e.message);
  } finally {
    button.disabled = false;
    button.removeAttribute("aria-busy");
  }
}

export const button = (label, work, kind = "", name) =>
  h("button", { type: "button", class: "btn " + kind, onclick: (e) => busy(e.currentTarget, work) }, name && icon(name), label);

export function copyButton(value, label = "Copy") {
  return button(label, async () => {
    await navigator.clipboard.writeText(value);
    toast("Copied");
  }, "", "copy");
}

let serial = 0;
/** One labelled control. `options` makes a select and `rows` a textarea. */
export function field({ label, hint, options, rows, ...props }) {
  const id = "f" + ++serial;
  const attrs = { id, class: "input", "aria-describedby": hint && id + "h", ...props };
  const input = options
    ? h("select", { ...attrs, value: undefined }, options.map(([value, text]) => h("option", { value, selected: value === props.value }, text)))
    : h(rows ? "textarea" : "input", { ...attrs, rows });
  // Secrets can be checked before sending. The input keeps its type when hidden.
  const shown = props.type === "password" && h("div", { class: "relative" }, input,
    h("button", { type: "button", class: "absolute inset-y-0 right-0 px-3 text-[13px] text-muted hover:text-ink", "aria-controls": id, "aria-pressed": "false",
      onclick: (e) => {
        const show = input.type === "password";
        input.type = show ? "text" : "password";
        e.currentTarget.textContent = show ? "Hide" : "Show";
        e.currentTarget.setAttribute("aria-pressed", String(show));
      } }, "Show"));
  if (shown) input.classList.add("pr-16");
  return h("div", { class: "space-y-1.5" },
    h("label", { for: id, class: "block font-medium" }, label), shown || input,
    hint && h("p", { id: id + "h", class: "hint" }, hint));
}

/** A form that sends its named fields to `save` and shows errors in place. */
export function form({ fields, action, save, wide, extra }) {
  const problem = h("p", { class: "error", role: "alert", hidden: true });
  const submit = h("button", { class: "btn btn-primary" }, action);
  const node = h("form", { class: wide ? "space-y-4" : "max-w-md space-y-4" }, fields, problem,
    h("div", { class: "flex flex-wrap gap-2" }, submit, extra));
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    problem.hidden = true;
    submit.disabled = true;
    submit.setAttribute("aria-busy", "true");
    try {
      await save(Object.fromEntries(new FormData(node)), node);
    } catch (e) {
      if (!(e instanceof ApiError)) console.error(e);
      problem.textContent = e.message;
      problem.hidden = false;
    } finally {
      submit.disabled = false;
      submit.removeAttribute("aria-busy");
    }
  });
  return node;
}

/** Shows a credential the server will not repeat. */
export function secret({ title, text, value, extra }) {
  return h("div", { class: "notice notice-good space-y-3", role: "status" },
    h("div", {}, h("h3", {}, title), h("p", { class: "mt-1" }, text)),
    h("p", { class: "code select-all rounded bg-canvas p-2.5" }, value),
    h("div", { class: "flex flex-wrap gap-2" }, copyButton(value), extra));
}

export function table(heads, rows, empty) {
  if (!rows.length) return h("p", { class: "text-muted" }, empty);
  return h("div", { class: "scroll" }, h("table", { class: "table" },
    h("thead", {}, h("tr", {}, heads.map((t) => h("th", { scope: "col" }, t || h("span", { class: "sr-only" }, "Actions"))))),
    h("tbody", {}, rows.map((cells) => h("tr", {}, cells.map((c, i) => h("td", { "data-label": heads[i] || null }, c === "" ? null : c)))))));
}

export const section = (title, text, ...children) => h("section", { class: "section space-y-4" },
  h("div", { class: "max-w-[68ch] space-y-1" }, h("h2", {}, title), text && h("p", { class: "text-muted" }, text)), children);

export const page = (title, ...children) => h("div", { class: "mx-auto max-w-5xl px-5 py-7 md:px-9" },
  h("h1", { tabindex: "-1", class: "mb-7" }, title), children);

export const bones = () => h("div", { class: "space-y-3 p-7", "aria-busy": "true" }, h("span", { class: "sr-only" }, "Loading"),
  ["w-40 h-6", "w-full h-4", "w-5/6 h-4", "w-2/3 h-4"].map((c) => h("div", { class: "bone " + c })));

const STATUS = {
  queued: ["Queued", "info"], submitting: ["Sending", "info"], accepted: ["Accepted", "good"],
  failed: ["Failed", "bad"], unknown: ["Unknown", "warn"],
  sending: ["Sending", "info"], delivered: ["Delivered", "good"], exhausted: ["Gave up", "bad"], cancelled: ["Cancelled", ""],
  sent: ["Sent", "info"], delayed: ["Delayed", "warn"], bounced: ["Bounced", "bad"], complained: ["Marked as spam", "bad"],
};
export const badge = (text, kind) => h("span", { class: "badge" + (kind ? " badge-" + kind : "") }, text);
/** Waiting for the time it was scheduled for, rather than for the provider. */
export const scheduled = (s) => s.status === "queued" && s.send_at != null && new Date(s.send_at) > new Date();
/** A send's badge. */
export const sendStatus = (s) => scheduled(s) ? badge("Scheduled", "info") : status(s.status);
/** Delivery of one recipient. A message that never left has no report to wait for. */
export const delivery = (s, r) => r.delivery ? status(r.delivery)
  : h("span", { class: "text-muted" }, s.status === "cancelled" ? "Not sent" : "No report yet");
/** Asks, then cancels a waiting send. True once it is cancelled. */
export async function cancelSend(work) {
  if (!await confirm({ title: "Cancel this message?", text: "It will not be sent, and its content is removed.", action: "Cancel message", danger: true })) return false;
  await work();
  toast("Message cancelled");
  return true;
}
export const statusName = (code) => STATUS[code]?.[0] ?? code;
export const status = (code) => badge(...(STATUS[code] ?? [code, ""]));

const REASONS = {
  provider_deferred: "The provider asked to try later", provider_rate_limited: "The provider is limiting how fast mail goes out; it will be tried again", provider_rejected: "The provider refused the message",
  relay_unavailable: "The relay could not be reached", relay_not_deployed: "Waiting for an operator to activate the provider settings",
  relay_not_configured: "No sending provider is configured", relay_authentication_failed: "The provider refused the saved credentials",
  relay_changed: "Provider settings changed during sending", worker_interrupted: "The worker stopped and will try again",
  restored_from_backup: "The server was restored from a backup, so this message may have been sent already",
  response_lost: "The provider's answer was lost", mailbox_disabled: "The mailbox is disabled", account_paused: "The account was paused when it was due",
  recipient_suppressed: "A recipient is blocked", resolved_by_admin: "Marked as failed by an admin",
  destination_unavailable: "The endpoint had a temporary error", destination_rejected: "The endpoint refused the event",
  destination_revoked: "The destination was removed", destination_not_allowed: "This address is no longer allowed",
  subscription_expired: "The browser's subscription expired", push_rejected: "The push service refused the event",
  push_not_configured: "Push is not set up on this server", connection_failed: "Could not connect", timeout: "No answer in time",
  internal_error: "FayMail had an internal error",
  forward_stopped: "Forwarding to this address was stopped or paused before it was sent", deleted: "The message was deleted before it was forwarded",
  too_late: "It waited longer than a day, so it was not forwarded",
};
export const reason = (code) => code ? REASONS[code] ?? code.replaceAll("_", " ") : "";

export function bytes(n) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < 4) { n /= 1024; i++; }
  return (i && n < 10 ? n.toFixed(1) : Math.round(n)) + " " + units[i];
}

const full = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
const clock = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });
const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const old = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });
/** Short date with the exact time on hover. */
const dateOnly = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "long", year: "numeric" });
/** A day without the time, such as 20 December 2026. */
export function on(value) {
  const date = new Date(value);
  return h("time", { datetime: value, title: full.format(date), class: "whitespace-nowrap" }, dateOnly.format(date));
}

/** When someone last signed in: always with a day, since "03:24" alone reads as a duration. */
export function seen(value) {
  if (!value) return "Never";
  const node = when(value);
  if (new Date(value).toDateString() === new Date().toDateString()) node.textContent = `Today, ${node.textContent}`;
  return node;
}

export function when(value, long) {
  if (!value) return "Never";
  const date = new Date(value), now = new Date();
  const text = long ? full.format(date) : date.toDateString() === now.toDateString() ? clock.format(date)
    : date.getFullYear() === now.getFullYear() ? `${day.format(date)}, ${clock.format(date)}` : old.format(date);
  return h("time", { datetime: value, title: full.format(date), class: "whitespace-nowrap" }, text);
}
