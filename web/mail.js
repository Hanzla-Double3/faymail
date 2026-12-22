// Inbox, sent mail and compose.
import {
  bones, button, bytes, field, form, h, icon, mailHtml, page, reason, request, status, statusName, table, toast, when, workerUrl,
} from "./ui.js";

const draft = {};
let refresh = () => {};
/** A push event is only a hint to look for new mail. */
export const onPush = (event) => refresh(event.mailbox_id);

async function save(key, path, name) {
  const url = URL.createObjectURL(await request(key, "GET", path, { raw: true }));
  h("a", { href: url, download: name }).click();
  setTimeout(() => URL.revokeObjectURL(url), 60000);
}

// Devices. The browser keeps one subscription, and FayMail links it to each mailbox.
const slot = (key) => "push:" + key.key_id;
const unb64 = (text) => Uint8Array.from(atob(text.replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0));

async function subscribe(key) {
  const { public_key } = await request(key, "GET", "push/key");
  if (await Notification.requestPermission() !== "granted")
    throw new Error("Notifications are blocked for this site. Allow them in the browser's site settings.");
  await navigator.serviceWorker.register(workerUrl());
  const { pushManager } = await navigator.serviceWorker.ready;
  const wanted = unb64(public_key);
  let device = await pushManager.getSubscription();
  const bound = new Uint8Array(device?.options.applicationServerKey ?? []);
  if (device && (bound.length !== wanted.length || bound.some((b, i) => b !== wanted[i]))) {
    await device.unsubscribe();
    device = null;
  }
  device ??= await pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: wanted }).catch(() => {
    throw new Error("This browser could not reach its push service. Try again later.");
  });
  const result = await request(key, "POST", "push/subscriptions", { body: device.toJSON() });
  localStorage.setItem(slot(key), result.subscription_id);
  return result;
}

function deviceButton(key) {
  if (!key.push_register || !("PushManager" in window)) return null;
  const node = h("span", {});
  const draw = () => {
    const id = localStorage.getItem(slot(key));
    node.replaceChildren(id
      ? button("Stop notifying", async () => {
        await request(key, "DELETE", "push/subscriptions/" + id).catch((e) => { if (e.status !== 404) throw e; });
        localStorage.removeItem(slot(key));
        draw();
        toast("This device will no longer be notified");
      }, "", "bell")
      : button("Notify this device", async () => {
        const { mode } = await subscribe(key);
        draw();
        toast(mode === "push" ? "This device will be notified about new mail"
          : "Device saved. An admin still has to switch this mailbox to push notifications.");
      }, "", "bell"));
  };
  draw();
  // Browsers can replace a subscription. Register the current one again.
  if (localStorage.getItem(slot(key)) && Notification.permission === "granted") subscribe(key).catch(() => {});
  return node;
}

/** `#/mail/{box}/inbox/in/{folder}/{message}` opens a folder other than the INBOX. */
const place = (rest) => rest[0] === "in" ? [rest[1] || null, rest[2]] : [null, rest[0]];

async function inbox(box, rest) {
  const key = box.read;
  let [folder, open] = place(rest);
  const path = (extra = {}) => {
    const query = new URLSearchParams({ ...extra, ...(folder && { folder }) }).toString();
    return "mail" + (query ? "?" + query : "");
  };
  const link = (id) => `#/mail/${box.id}/inbox` + (folder ? "/in/" + encodeURIComponent(folder) : "") + (id ? "/" + id : "");
  // An older server has no folders. The INBOX still works.
  const [first, listed] = await Promise.all([request(key, "GET", path()), request(key, "GET", "mail/folders").catch(() => ({ folders: [] }))]);
  let mail = first.emails, more = first.has_more, folders = listed.folders, selected, shown = 0, loaded = 0;
  const current = () => folders.find((f) => (f.id ?? null) === folder);
  const name = () => folder ? current()?.display_name ?? "Folder" : "Inbox";
  const outgoing = () => ["sent", "drafts"].includes(current()?.special);

  const title = h("h1", { tabindex: "-1", class: "mr-auto" });
  const tools = h("div", { class: "flex flex-wrap items-center gap-2" });
  const pick = h("select", { id: "folder-pick", class: "input", onchange: (e) => {
    location.hash = `#/mail/${box.id}/inbox` + (e.target.value ? "/in/" + encodeURIComponent(e.target.value) : "");
  } });
  const picker = h("div", { class: "border-b border-line px-4 py-2" }, h("label", { for: "folder-pick", class: "sr-only" }, "Folder"), pick);
  const rows = h("div", {});
  const list = h("section", { "aria-label": "Messages", class: "flex min-h-0 w-full flex-col border-line lg:w-96 lg:shrink-0 lg:border-r" },
    h("div", { class: "flex shrink-0 flex-wrap items-center gap-2 border-b border-line px-4 py-3" }, title, tools),
    picker,
    h("div", { class: "min-h-0 flex-1 overflow-y-auto" }, rows));
  const reader = h("section", { "aria-label": "Message", class: "min-h-0 min-w-0 flex-1 overflow-y-auto" });
  const node = h("div", { class: "flex h-full" }, list, reader);

  function header() {
    title.textContent = name();
    // Push tells about new mail, which arrives in the INBOX.
    tools.replaceChildren(...[!folder && deviceButton(key), button("Refresh", () => check(), "", "sync")].filter(Boolean));
    picker.hidden = folders.length < 2;
    pick.replaceChildren(...folders.map((f) => h("option", { value: f.id ?? "", selected: (f.id ?? null) === folder },
      (f.id ? f.display_name : "Inbox") + (f.unseen ? ` (${f.unseen} unread)` : ""))));
  }

  function empty() {
    if (!folder) return [h("h2", {}, "No mail yet"), h("p", { class: "text-muted" }, `Messages sent to ${box.address} appear here within seconds of arriving.`)];
    if (current()?.special === "sent") return [h("h2", {}, "Nothing in Sent"),
      h("p", { class: "text-muted" }, "Mail apps save what they send here. So does the API, when this mailbox keeps copies.")];
    return [h("h2", {}, `Nothing in ${name()}`), h("p", { class: "text-muted" }, "Messages that mail apps move or save here appear in this list.")];
  }

  function draw() {
    const out = outgoing();
    rows.replaceChildren(...mail.map((m) => h("a", { class: "row", href: link(m.id), "aria-current": m.id === selected && "true" },
      h("span", { class: "flex items-baseline gap-3" }, h("span", { class: "min-w-0 flex-1 truncate font-medium" },
        out ? (m.to ? "To " + m.to : "No recipient") : m.from || "Unknown sender"),
        h("span", { class: "text-[13px] text-muted" }, when(m.received_at))),
      h("span", { class: "mt-0.5 flex items-center gap-2 text-muted" }, h("span", { class: "min-w-0 flex-1 truncate" }, m.subject || "No subject"),
        m.has_attachments && h("span", {}, icon("clip"), h("span", { class: "sr-only" }, "Has attachments"))))));
    if (!mail.length) rows.append(h("div", { class: "space-y-1 p-6" }, ...empty()));
    if (more) rows.append(h("div", { class: "p-4" }, button("Load older", async () => {
      const next = await request(key, "GET", path({ before: mail.at(-1).id }));
      mail = [...mail, ...next.emails];
      more = next.has_more;
      draw();
    })));
  }

  async function check() {
    const latest = await request(key, "GET", path());
    const fresh = latest.emails.filter((m) => !mail.length || BigInt(m.id) > BigInt(mail[0].id));
    if (!fresh.length) return;
    // More than a page arrived, so start over instead of leaving a gap.
    if (latest.has_more && fresh.length === latest.emails.length) [mail, more] = [latest.emails, latest.has_more];
    else mail = [...fresh, ...mail];
    draw();
  }

  /** Another folder: its first page replaces the list. */
  async function switchTo(next) {
    const mine = ++loaded;
    folder = next;
    rows.replaceChildren(bones());
    const [page, latest] = await Promise.all([request(key, "GET", path()), request(key, "GET", "mail/folders").catch(() => ({ folders }))]);
    if (mine !== loaded) return false;
    [mail, more, folders] = [page.emails, page.has_more, latest.folders];
    header();
    return true;
  }

  async function update(rest) {
    const [next, id] = place(rest);
    if (next !== folder && !await switchTo(next)) return;
    const mine = ++shown;
    selected = id;
    draw();
    // Small screens show the list or the message.
    list.classList.toggle("max-lg:hidden", Boolean(id));
    reader.classList.toggle("max-lg:hidden", !id);
    if (!id) return reader.replaceChildren(h("p", { class: "p-8 text-muted" }, mail.length ? "Select a message to read it." : ""));
    reader.replaceChildren(bones());
    let content;
    try {
      content = message(box, await request(key, "GET", "mail/" + encodeURIComponent(id)), { back: link(), place: name(), outgoing: outgoing() });
    } catch (e) {
      content = h("div", { class: "space-y-4 p-8" }, h("p", {}, e.message), button("Try again", () => update(rest)));
    }
    if (mine !== shown) return;
    reader.replaceChildren(content);
    reader.scrollTop = 0;
    content.querySelector("h2")?.focus({ preventScroll: true });
  }

  const quiet = () => { if (!document.hidden) check().catch(() => {}); };
  const timer = setInterval(quiet, 30000);
  document.addEventListener("visibilitychange", quiet);
  refresh = (id) => { if (id === box.id) check().catch(() => {}); };
  header();
  update(rest);
  return { node, update, stop() {
    clearInterval(timer);
    document.removeEventListener("visibilitychange", quiet);
    refresh = () => {};
  } };
}

function message(box, mail, { back, place, outgoing }) {
  const key = box.read, text = mail.text?.trim();
  const body = h("div", {});
  const plain = () => body.replaceChildren(h("div", { class: "mail whitespace-pre-wrap" }, text || "This message has no text."));
  const rich = () => {
    const view = h("div", { class: "mail" });
    view.innerHTML = mailHtml(mail.html);
    body.replaceChildren(view);
  };
  const toggle = mail.html && text && h("button", { class: "btn", "aria-pressed": "false", onclick: ({ currentTarget: b }) => {
    const on = b.getAttribute("aria-pressed") !== "true";
    b.setAttribute("aria-pressed", String(on));
    on ? rich() : plain();
  } }, "Show formatting");
  if (mail.html && !text) rich(); else plain();

  const reply = box.send && !outgoing && mail.from && h("a", { class: "btn btn-primary", href: `#/mail/${box.id}/compose`, onclick: () => {
    const subject = mail.subject ?? "";
    draft[box.id] = {
      to: mail.reply_to || mail.from, cc: "", reply_to: "", files: [], subject: /^re:/i.test(subject) ? subject : "Re: " + subject,
      text: `\n\nOn ${new Date(mail.received_at).toLocaleString()}, ${mail.from} wrote:\n` + (text ?? "").split("\n").map((l) => "> " + l).join("\n"),
      id: crypto.randomUUID(),
    };
  } }, "Reply");
  return h("article", { class: "space-y-6 px-5 py-6 md:px-8" },
    h("div", { class: "flex flex-wrap items-center gap-2" },
      h("a", { class: "btn btn-quiet lg:hidden", href: back }, icon("back"), place), reply, toggle,
      button("Download original", () => save(key, `mail/${mail.id}/raw`, `mail-${mail.id}.eml`), "", "down")),
    h("header", { class: "space-y-1.5" },
      h("h2", { tabindex: "-1", class: "text-lg! break-words outline-none" }, mail.subject || "No subject"),
      outgoing
        ? h("p", { class: "text-muted" }, "To ", h("span", { class: "text-ink break-all" }, mail.to || "no one"))
        : h("p", { class: "text-muted" }, h("span", { class: "text-ink break-all" }, mail.from || "Unknown sender"), " to ", box.address),
      h("p", { class: "hint" }, when(mail.received_at, true), " · ", bytes(mail.size_bytes),
        mail.from && mail.envelope_from && mail.from.toLowerCase() !== mail.envelope_from.toLowerCase() && [" · Sent through ", mail.envelope_from],
        mail.reply_to && mail.reply_to.toLowerCase() !== mail.from?.toLowerCase() && [" · Replies go to ", mail.reply_to])),
    mail.parse_warning && h("p", { class: "notice notice-warn" }, "This message is damaged or unusual, so parts may be missing here. The original download is complete."),
    body,
    mail.attachments.length > 0 && h("section", { class: "space-y-2 border-t border-line pt-5" }, h("h3", {}, "Attachments"),
      h("ul", { class: "space-y-2" }, mail.attachments.map((a) => h("li", { class: "flex flex-wrap items-center gap-3" },
        h("span", { class: "break-all" }, a.name || "Unnamed file"), h("span", { class: "hint" }, bytes(a.size_bytes)),
        button("Download", () => save(key, `mail/${mail.id}/attachments/${a.part}`, a.name || `attachment-${a.part}.bin`), "", "down"))))));
}

const MAX_FILES = 20, MAX_ATTACHED = 10 * 1024 * 1024;
const base64 = (file) => new Promise((resolve, reject) => {
  const reader = new FileReader();
  reader.onload = () => resolve(reader.result.slice(reader.result.indexOf(",") + 1));
  reader.onerror = () => reject(new Error(`"${file.name}" can no longer be read. Remove it and attach it again.`));
  reader.readAsDataURL(file);
});
// The server refuses names that contain a path or characters that reorder text.
const safeName = (name) => name.replace(/[\p{Cc}\/\\\u200e\u200f\u202a-\u202e\u2066-\u2069]/gu, "_");
const mediaType = (type) => /^(?!multipart|message)[\w.+-]+\/[\w.+-]+$/i.test(type) ? type : undefined;

/** The chosen files stay in the draft until the message is queued. */
function filePicker(mail) {
  const problem = h("p", { class: "error", role: "alert", hidden: true });
  const list = h("ul", { class: "space-y-2" });
  const total = h("p", { class: "hint" });
  const pick = h("input", { type: "file", multiple: true, hidden: true, onchange: () => {
    const next = [...mail.files, ...pick.files];
    pick.value = "";
    const empty = next.find((f) => !f.size);
    const error = empty ? `"${empty.name}" is empty.`
      : next.length > MAX_FILES ? `Attach up to ${MAX_FILES} files.`
      : next.reduce((sum, f) => sum + f.size, 0) > MAX_ATTACHED ? "Attachments can total 10 MB. Share larger files with a link." : "";
    problem.textContent = error;
    problem.hidden = !error;
    if (!error) mail.files = next;
    draw();
  } });
  const add = h("button", { type: "button", class: "btn", onclick: () => pick.click() }, icon("clip"), "Attach files");
  const draw = () => {
    list.hidden = !mail.files.length;
    list.replaceChildren(...mail.files.map((file) => h("li", { class: "flex flex-wrap items-center gap-x-3 gap-y-1" },
      h("span", { class: "break-all" }, file.name), h("span", { class: "hint" }, bytes(file.size)),
      h("button", { type: "button", class: "btn btn-quiet", "aria-label": "Remove " + file.name, onclick: () => {
        mail.files = mail.files.filter((f) => f !== file);
        problem.hidden = true;
        draw();
        add.focus();
      } }, "Remove"))));
    total.textContent = mail.files.length ? `${bytes(mail.files.reduce((sum, f) => sum + f.size, 0))} of 10 MB used` : "Up to 10 MB in total.";
  };
  draw();
  return h("div", { class: "space-y-2" }, list, problem, h("div", { class: "flex flex-wrap items-center gap-3" }, add, pick, total));
}

async function compose(box) {
  const key = box.send;
  const mail = draft[box.id] ??= { to: "", cc: "", reply_to: "", subject: "", text: "", files: [], id: crypto.randomUUID() };
  const keep = (name) => ({ name, value: mail[name], oninput: (e) => { mail[name] = e.target.value; } });
  /** A field that starts as a button, unless the draft already uses it. */
  const optional = (label, name, hint) => {
    const input = () => field({ label, ...keep(name), autocomplete: "off", inputmode: "email", hint });
    if (mail[name]) return [input(), null];
    const slot = h("div", { hidden: true });
    const open = h("button", { type: "button", class: "btn btn-quiet", onclick: () => {
      slot.replaceChildren(input());
      slot.hidden = false;
      open.remove();
      slot.querySelector("input").focus();
    } }, icon("plus"), label);
    return [slot, open];
  };
  const [cc, openCc] = optional("Cc", "cc", "Separate addresses with commas. Everyone sees these too.");
  const [replyTo, openReplyTo] = optional("Reply-To", "reply_to", `One address. Replies go there instead of ${box.address}.`);
  const split = (text) => text.split(/[,;\s]+/).filter(Boolean);
  const node = form({
    wide: true, action: "Send",
    fields: [
      h("p", {}, h("span", { class: "text-muted" }, "From "), box.address),
      field({ label: "To", ...keep("to"), required: true, autocomplete: "off", inputmode: "email",
        hint: "Separate addresses with commas. Up to 50 with Cc, and everyone sees the full list." }),
      cc, replyTo,
      (openCc || openReplyTo) && h("div", { class: "-ml-2 flex flex-wrap gap-1" }, openCc, openReplyTo),
      field({ label: "Subject", ...keep("subject"), required: true, maxlength: "900" }),
      field({ label: "Message", ...keep("text"), required: true, rows: "14" }),
      filePicker(mail),
    ],
    save: async () => {
      const copies = split(mail.cc), reply = mail.reply_to.trim();
      const attachments = await Promise.all(mail.files.map(async (file) => (
        { name: safeName(file.name), content_type: mediaType(file.type), content: await base64(file) })));
      try {
        // The same ID after a lost response returns the first job, so nothing is sent twice.
        const job = await request(key, "POST", "send", { headers: { "Idempotency-Key": mail.id }, body: {
          to: split(mail.to), ...(copies.length && { cc: copies }), ...(reply && { reply_to: reply }),
          subject: mail.subject, text: mail.text, ...(attachments.length && { attachments }) } });
        delete draft[box.id];
        location.hash = `#/mail/${box.id}/sent/${job.id}`;
      } catch (e) {
        if (e.code === "idempotency_key_reused") mail.id = crypto.randomUUID();
        throw e;
      }
    },
  });
  return { node: h("div", { class: "max-w-3xl" }, page("New message", node)) };
}

const EXPLAIN = {
  queued: "Waiting to be handed to the provider. FayMail keeps trying for 24 hours.",
  submitting: "Being handed to the provider now.",
  accepted: "The provider accepted this message. Delivery is confirmed separately for each recipient.",
  failed: "This message was not sent and will not be tried again.",
  unknown: "FayMail cannot tell whether this message was sent. It may have arrived, so it will not be sent again automatically. An admin can check the provider and settle it.",
};

async function sent(box, [open]) {
  const key = box.send;
  let timer, stopped = false;
  const stop = () => { stopped = true; clearTimeout(timer); };
  if (!open) {
    const first = await request(key, "GET", "send");
    let sends = first.sends, more = first.has_more;
    const body = h("div", { class: "space-y-4" });
    const draw = () => body.replaceChildren(table(["To", "Subject", "Status", "Created"], sends.map((s) => [
      h("a", { href: `#/mail/${box.id}/sent/${s.id}`, class: "font-medium" }, s.recipients[0], s.recipients.length > 1 && ` and ${s.recipients.length - 1} more`),
      s.subject ?? h("span", { class: "text-muted" }, "Removed after sending"),
      h("div", {}, status(s.status), s.error && h("div", { class: "hint mt-1" }, reason(s.error))), when(s.created_at)]),
    "Nothing sent yet. Messages sent here or through the API with this mailbox appear in this list."),
    more ? button("Load older", async () => {
      const next = await request(key, "GET", "send?before=" + sends.at(-1).id);
      sends = [...sends, ...next.sends];
      more = next.has_more;
      draw();
    }) : "");
    draw();
    return { node: page("Sent", body), stop };
  }
  const body = h("div", { class: "space-y-6" });
  async function show() {
    const job = await request(key, "GET", "send/" + encodeURIComponent(open));
    // replaceChildren would print absent optional parts as "null" or "false".
    body.replaceChildren(...[
      h("div", { class: "notice space-y-1 " + ({ unknown: "notice-warn", failed: "notice-bad" }[job.status] ?? "") },
        h("h2", {}, statusName(job.status)), h("p", {}, EXPLAIN[job.status]),
        job.error && h("p", { class: "font-medium" }, reason(job.error), job.smtp_code && ` (SMTP ${job.smtp_code})`)),
      table(["Recipient", "Delivery", "Updated"], job.recipients.map((r) => [h("span", {}, h("span", { class: "break-all" }, r.address), r.type === "cc" && h("span", { class: "badge ml-2" }, "Cc")),
        r.delivery ? status(r.delivery) : h("span", { class: "text-muted" }, "No report yet"), r.updated_at ? when(r.updated_at) : "–"])),
      job.reply_to && h("p", { class: "text-muted" }, "Replies go to ", h("span", { class: "text-ink break-all" }, job.reply_to)),
      job.attachments?.length > 0 && h("section", { class: "space-y-2" }, h("h3", {}, "Attachments"),
        h("ul", { class: "space-y-1" }, job.attachments.map((f) => h("li", {}, h("span", { class: "break-all" }, f.name), " ", h("span", { class: "hint" }, bytes(f.size_bytes))))),
        h("p", { class: "hint" }, "FayMail removes its copy once the outcome is final.")),
      h("p", { class: "hint" }, "Created ", when(job.created_at, true), ` · ${job.attempts} ${job.attempts === 1 ? "attempt" : "attempts"}`,
        job.next_attempt_at && [" · Next attempt ", when(job.next_attempt_at, true)])].filter((c) => c != null && c !== false));
    const active = ["queued", "submitting"].includes(job.status);
    if (active && !stopped) timer = setTimeout(() => show().catch(() => {}), 3000);
  }
  await show();
  return { stop, node: page("Sent message", h("p", { class: "-mt-4 mb-6" }, h("a", { href: `#/mail/${box.id}/sent` }, "All sent mail")), body) };
}

/** Opening another sent message loads a new page. */
const fresh = (view) => async (...args) => ({ ...await view(...args), update: undefined });
export const mailViews = { inbox, sent: fresh(sent), compose };
