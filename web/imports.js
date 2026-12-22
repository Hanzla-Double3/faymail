// Importing mail from another provider or an export file: start, preview, follow and finish.
import { ApiError, badge, button, bytes, confirm, field, h, page, request, section, table, toast, when } from "./ui.js";

const ACTIVE = ["uploading", "reading", "ready", "copying", "syncing", "finishing", "paused"];
const STATES = {
  uploading: ["Uploading", "info"], reading: ["Reading the file", "info"], ready: ["Choose folders", "warn"],
  copying: ["Copying", "info"], syncing: ["Keeping in step", "good"], finishing: ["Finishing", "info"],
  paused: ["Paused", "warn"], done: ["Finished", "good"], failed: ["Stopped", "bad"], cancelled: ["Cancelled", ""],
};
const count = (n) => Number(n).toLocaleString();
const plural = (n, one, many = one + "s") => `${count(n)} ${n === 1 ? one : many}`;
const external = (href, text) => h("a", { href, target: "_blank", rel: "noopener noreferrer" }, text);
/** Where an import's mail comes from, as people know it. */
const origin = (i) => i.upload?.file_name ?? i.username;
const NO_LABEL = "(No label)";
const folderName = (f) => f.name === NO_LABEL ? "No label (archived)" : f.name === "INBOX" ? "Inbox" : f.name;

/** Raw server replies stay under a toggle. Open toggles survive the 4-second redraw. */
const opened = new Set();
function details(key, raw) {
  if (!raw) return null;
  return h("details", { class: "text-[13px] text-muted", open: opened.has(key), ontoggle: (e) => e.target.open ? opened.add(key) : opened.delete(key) },
    h("summary", { class: "cursor-pointer text-accent" }, "Details"),
    h("p", { class: "mt-1 break-words font-mono text-[12px]" }, "The old server said: " + raw));
}

/** A refused sign-in: what to do, the provider's help page, and what the server said. */
function problem(e) {
  const box = h("div", { class: "notice notice-bad max-w-xl space-y-1.5", role: "alert" }, h("p", {}, e.message));
  if (e instanceof ApiError && e.body?.help) box.append(h("p", {}, external(e.body.help, "How to do this at your provider")));
  if (e instanceof ApiError && e.body?.detail) box.append(details("check", e.body.detail));
  return box;
}

const progress = (done, total, label) =>
  h("progress", { class: "meter", max: "1", value: total > 0 ? Math.min(done / total, 1) : 1, "aria-label": label });

/** The Import mail card on a mailbox's page. */
export async function importSection(box, { base, call }) {
  const { imports } = await call("GET", `/mailboxes/${box.mailbox_id}/imports`);
  const href = `${base}mailboxes/${box.mailbox_id}/import`;
  const running = imports.find((i) => ACTIVE.includes(i.state));
  const past = imports.filter((i) => !ACTIVE.includes(i.state));
  const totals = (i) => i.folders.filter((f) => f.selected).reduce((t, f) =>
    ({ done: t.done + f.imported + f.present + f.failed, all: t.all + f.messages }), { done: 0, all: 0 });
  const note = (i) => ({
    uploading: "Waiting for the rest of the file. Open the import and choose the same file to carry on.",
    reading: "FayMail is reading the file to list its folders. Nothing is copied yet.",
    ready: "The file is read. Choose which folders to copy.",
  })[i.state] ?? (i.first_pass_at ? ["First copy finished ", when(i.first_pass_at), ". New mail is brought over every 10 minutes until you finish the move."]
    : `${count(totals(i).done)} of about ${count(totals(i).all)} messages handled.`);
  return section("Import mail", running ? null : "Copy mail from Gmail, Yahoo, iCloud and other providers with an app password, or upload an export file. Folders, dates and read state come along. Nothing changes at the old provider.",
    running && h("div", { class: "max-w-xl space-y-2" },
      h("div", { class: "flex flex-wrap items-center gap-2" }, badge(...STATES[running.state]), h("span", {}, "From ", h("span", { class: "font-medium break-all" }, origin(running)))),
      ["copying", "syncing", "finishing", "paused"].includes(running.state) && progress(totals(running).done, totals(running).all, "Import progress"),
      h("p", { class: "hint" }, note(running))),
    h("a", { class: "btn" + (running ? "" : " btn-primary"), href: running ? `${href}/${running.import_id}` : href }, running ? "View import" : "Start an import"),
    past.length > 0 && table(["From", "Result", "Copied", "Ended"], past.map((i) => [
      h("a", { class: "break-all", href: `${href}/${i.import_id}` }, origin(i)), badge(...STATES[i.state]),
      count(i.folders.reduce((n, f) => n + f.imported, 0)), when(i.finished_at)]), ""));
}

/** #/admin/…/mailboxes/ID/import[/IMPORT]: the flow, or one import's progress. */
export async function importPage(key, box, { base, call }, importId) {
  const back = h("p", { class: "-mt-5 mb-7" }, h("a", { href: `${base}mailboxes/${box.mailbox_id}` }, "Back to the mailbox"));
  if (!importId) {
    const { imports } = await call("GET", `/mailboxes/${box.mailbox_id}/imports`);
    const running = imports.find((i) => ACTIVE.includes(i.state));
    if (running) importId = running.import_id;
  }
  if (importId) return { node: page("Import mail into " + box.address, back, await follow(key, box, call, importId)) };
  const presets = await call("GET", "/imports/presets");
  if (!presets.enabled) return { node: page("Import mail into " + box.address, back, h("p", { class: "notice max-w-xl" }, "This server does not import mail from other providers.")) };
  const holder = h("div", {});
  const open = (id) => { location.hash = `${base}mailboxes/${box.mailbox_id}/import/${id}`.slice(1); };
  let kind = "imap";
  const start = (values) => holder.replaceChildren(startForm(presets.presets, values, async (source) => {
    const preview = await call("POST", `/mailboxes/${box.mailbox_id}/imports/check`, source);
    const label = source.preset === "other" ? source.host : presets.presets.find((p) => p.id === source.preset)?.label;
    holder.replaceChildren(choose(preview, {
      where: `At ${label}`,
      intro: `Signed in as ${source.username}. Each folder lands in the folder shown. A message in several folders or labels is copied once, into the first.`,
      back: () => start(source),
      start: async (body) => {
        const made = await call("POST", `/mailboxes/${box.mailbox_id}/imports`, { ...source, ...body });
        toast("Import started");
        open(made.import_id);
      },
    }));
    window.scrollTo(0, 0);
  }, sourceChoice(kind, (k) => { kind = k; k === "upload" ? upload() : start({ preset: "gmail" }); })));
  const upload = () => holder.replaceChildren(uploadForm(key, box, call, sourceChoice(kind, (k) => { kind = k; k === "upload" ? upload() : start({ preset: "gmail" }); }), open));
  start({ preset: "gmail" });
  return { node: page("Import mail into " + box.address, back, holder) };
}

/** The two ways in: sign in to the old provider, or upload an export. */
function sourceChoice(kind, pick) {
  const option = (value, title, text) => h("label", { class: "flex cursor-pointer items-start gap-3 rounded-md border border-line p-3" + (kind === value ? " bg-side" : "") },
    h("input", { type: "radio", name: "imp-source", value, checked: kind === value, class: "mt-1 shrink-0", onchange: () => pick(value) }),
    h("span", {}, h("span", { class: "font-medium" }, title), h("br"), h("span", { class: "text-muted" }, text)));
  return h("fieldset", { class: "max-w-xl space-y-2" }, h("legend", { class: "sr-only" }, "Where the mail comes from"),
    option("imap", "From the old provider", "Sign in with an app password. Keeps in step until you finish the move."),
    option("upload", "Upload an export file", "A Google Takeout archive, or mbox files from Thunderbird, Apple Mail and others. One copy, as of the export."));
}

/** Uploads keep sending while the page changes: by import id. */
const uploads = new Map();
/** Why an upload stopped sending, shown when the same file is chosen again. */
const stopped = new Map();
const CHUNK = 8 * 1024 * 1024;
const hex = (buf) => [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
const sha256 = async (blob) => hex(await crypto.subtle.digest("SHA-256", await blob.arrayBuffer()));

/** Sends the pieces the server is missing, two at a time, then completes. */
function send(key, made, file) {
  const id = made.import_id;
  const job = { file, sent: made.upload.received_bytes, total: file.size, paused: false, stopped: false, error: null, started: Date.now(), from: made.upload.received_bytes, listeners: new Set() };
  const queue = [...made.upload.missing];
  const notify = () => job.listeners.forEach((f) => f());
  const one = async (n) => {
    const blob = file.slice(n * CHUNK, (n + 1) * CHUNK);
    const digest = await sha256(blob);
    for (let attempt = 0; ; attempt++) {
      let res;
      try {
        res = await fetch(`/v1/admin/imports/${id}/pieces/${n}`, { method: "PUT", credentials: "same-origin", body: blob,
          headers: { "X-FayMail-Key": key?.key_id ?? "none", "Content-Type": "application/octet-stream", "X-Content-SHA256": digest } });
      } catch {
        res = null;
      }
      if (res?.ok) break;
      const reply = res && await res.json().catch(() => undefined);
      if (res && res.status < 500 && res.status !== 429 && res.status !== 408) throw new ApiError(res.status, reply?.error, reply);
      if (attempt >= 5 || job.stopped) throw new ApiError(res?.status ?? 0, reply?.error, reply);
      await new Promise((r) => setTimeout(r, 2000 * (attempt + 1)));
    }
    job.sent += blob.size;
    notify();
  };
  const lane = async () => {
    while (queue.length && !job.stopped) {
      while (job.paused && !job.stopped) await new Promise((r) => setTimeout(r, 300));
      if (job.stopped) return;
      await one(queue.shift());
    }
  };
  job.done = Promise.all([lane(), lane()]).then(async () => {
    if (job.stopped) return;
    await request(key, "POST", `admin/imports/${id}/complete`);
    uploads.delete(id);
    notify();
  }).catch((e) => {
    job.error = e;
    if (!job.stopped) stopped.set(id, e);
    job.stopped = true;
    uploads.delete(id);
    notify();
  });
  uploads.set(id, job);
  return job;
}

/** A file input styled as a button with the chosen name and size; files can also be dropped on it. */
function filePicker(id, accept) {
  const input = h("input", { id, type: "file", name: "file", class: "sr-only", accept });
  const chosen = h("span", { class: "min-w-0 break-all text-muted" }, "No file chosen");
  const zone = h("div", { class: "flex flex-wrap items-center gap-3 rounded-md border border-dashed border-line p-3" },
    h("button", { type: "button", class: "btn", onclick: () => input.click() }, "Choose file"), chosen,
    h("span", { class: "hidden text-[13px] text-muted md:inline" }, "or drop it here"));
  const show = () => {
    const f = input.files[0];
    chosen.textContent = f ? `${f.name}, ${bytes(f.size)}` : "No file chosen";
    chosen.classList.toggle("text-muted", !f);
    chosen.classList.toggle("font-medium", Boolean(f));
  };
  input.addEventListener("change", show);
  zone.addEventListener("dragover", (e) => { e.preventDefault(); zone.classList.add("bg-side"); });
  zone.addEventListener("dragleave", () => zone.classList.remove("bg-side"));
  zone.addEventListener("drop", (e) => {
    e.preventDefault();
    zone.classList.remove("bg-side");
    if (!e.dataTransfer.files.length) return;
    const list = new DataTransfer();
    list.items.add(e.dataTransfer.files[0]);
    input.files = list.files;
    show();
  });
  return { input, node: h("div", {}, input, zone) };
}

/** Screen 1 for an upload: the file. */
function uploadForm(key, box, call, choice, open) {
  const { input, node: picker } = filePicker("imp-file", ".mbox,.zip,.tgz,.gz,application/mbox,application/zip,application/gzip");
  const shown = h("div", {});
  const submit = h("button", { class: "btn btn-primary" }, "Upload");
  const node = h("form", { class: "max-w-md space-y-4" },
    h("div", { class: "space-y-1.5" }, h("label", { for: "imp-file", class: "block font-medium" }, "Export file"), picker,
      h("p", { class: "hint" }, ".zip or .tgz from Google Takeout, a .zip of .mbox files, or one .mbox.")),
    h("p", { class: "notice" }, "From Gmail: at takeout.google.com choose only Mail, then download the .zip. Labels become folders here. ",
      external("https://support.google.com/accounts/answer/3024190", "How to export from Gmail")),
    h("p", { class: "hint" }, "Outlook: export as .mbox or use an import from the old provider. Mail that reaches the old provider after the export is not in the file; upload a newer export later (copies are skipped) or use an import from the old provider."),
    shown, h("div", { class: "flex flex-wrap gap-2" }, submit));
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    const file = input.files[0];
    shown.replaceChildren();
    if (!file) {
      shown.replaceChildren(h("p", { class: "notice notice-bad", role: "alert" }, "Choose the export file first."));
      return;
    }
    submit.disabled = true;
    submit.setAttribute("aria-busy", "true");
    try {
      const made = await call("POST", `/mailboxes/${box.mailbox_id}/uploads`,
        { file_name: file.name, size_bytes: file.size, first_sha256: await sha256(file.slice(0, CHUNK)) });
      send(key, made, file);
      open(made.import_id);
    } catch (e) {
      if (!(e instanceof ApiError)) console.error(e);
      shown.replaceChildren(problem(e));
    } finally {
      submit.disabled = false;
      submit.removeAttribute("aria-busy");
    }
  });
  return section("Where is the mail now?", "Copy it from the old provider over IMAP, or upload an export file. Either way FayMail keeps folders, dates and read state, and skips anything already here.",
    choice, node);
}

/** Screen 1: where the mail is now. */
function startForm(presets, values, check, choice) {
  const select = h("select", { id: "imp-preset", class: "input", name: "preset" },
    presets.map((p) => h("option", { value: p.id, selected: p.id === values.preset }, p.label + (p.available ? "" : " (not yet)"))));
  const server = h("p", { class: "hint" });
  const note = h("p", { class: "notice" });
  const help = h("p", { class: "hint" });
  const host = field({ label: "IMAP server", name: "host", placeholder: "imap.example.com", value: values.host ?? "", autocomplete: "off", spellcheck: "false" });
  const port = field({ label: "Port", name: "port", type: "number", min: "1", max: "65535", step: "1", value: String(values.port ?? 993),
    hint: "993 connects with TLS. 143 needs the server to offer STARTTLS." });
  const user = field({ label: "Address at the old provider", name: "username", required: true, value: values.username ?? "", autocomplete: "off", spellcheck: "false" });
  const pass = field({ label: "App password", name: "password", type: "password", required: true, autocomplete: "off",
    hint: "Stored encrypted while the import runs and deleted when it ends. Your normal password does not work here." });
  const shown = h("div", {});
  const submit = h("button", { class: "btn btn-primary" }, "Check");
  const node = h("form", { class: "max-w-md space-y-4" },
    h("div", { class: "space-y-1.5" }, h("label", { for: "imp-preset", class: "block font-medium" }, "Provider"), select, server),
    note, help, host, port, user, pass, shown, h("div", { class: "flex flex-wrap gap-2" }, submit));
  const update = () => {
    const p = presets.find((x) => x.id === select.value);
    const other = p.id === "other";
    server.textContent = other ? "" : `${p.host}, port ${p.port}, TLS.`;
    server.hidden = other;
    note.textContent = p.note;
    help.replaceChildren(...(p.help ? [external(p.help, `How to create an app password at ${p.label}`)] : []));
    help.hidden = !p.help;
    host.hidden = port.hidden = !other;
    host.querySelector("input").required = other;
    user.querySelector("label").textContent = other ? "Username" : `Address at ${p.label}`;
    for (const el of [user, pass]) el.hidden = !p.available;
    submit.disabled = !p.available;
  };
  select.addEventListener("change", update);
  update();
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    const v = Object.fromEntries(new FormData(node));
    const source = { preset: v.preset, username: v.username.trim(), password: v.password,
      ...(v.preset === "other" && { host: v.host.trim(), port: Number(v.port) }) };
    shown.replaceChildren();
    submit.disabled = true;
    submit.setAttribute("aria-busy", "true");
    submit.textContent = "Signing in…";
    try {
      await check(source);
    } catch (e) {
      if (!(e instanceof ApiError)) console.error(e);
      shown.replaceChildren(problem(e));
    } finally {
      submit.disabled = false;
      submit.removeAttribute("aria-busy");
      submit.textContent = "Check";
    }
  });
  return section("Where is the mail now?", "Copy it from the old provider over IMAP, or upload an export file. Either way FayMail keeps folders, dates and read state, and skips anything already here. Nothing is changed or deleted at the old provider.",
    choice, node);
}

/** Screen 2: which folders, and whether they fit. */
function choose(preview, { where, intro, back, start, extra }) {
  const folders = preview.folders;
  const ticks = new Map();
  const total = h("span", { class: "font-medium" });
  const meter = h("progress", { class: "meter", max: "1", "aria-label": "Storage after the import" });
  const fits = h("div", {});
  const packs = preview.storage.packs;
  const usePacks = packs && h("input", { type: "checkbox", name: "use_packs", class: "mt-1 shrink-0" });
  const free = preview.storage.free_bytes;
  // Gmail's All Mail holds every message once, so it is the size to expect.
  const estimate = () => {
    const chosen = folders.filter((f) => !f.skipped && ticks.get(f.source)?.checked);
    const all = chosen.find((f) => f.special === "all");
    if (!all) return chosen.reduce((n, f) => n + f.bytes, 0);
    return all.bytes + chosen.filter((f) => ["junk", "trash"].includes(f.special)).reduce((n, f) => n + f.bytes, 0);
  };
  const refresh = () => {
    const need = estimate();
    total.textContent = `About ${bytes(need)} to copy`;
    meter.value = free > 0 ? Math.min(need / free, 1) : 1;
    meter.classList.toggle("meter-full", need > free);
    fits.replaceChildren(need > free ? h("p", { class: "notice notice-warn" },
      `About ${bytes(need - free)} does not fit. The import pauses when storage is full and carries on when there is room. Free space or raise the limit${packs ? ", or let it add storage packs" : ""}.`) : "");
  };
  const rows = folders.map((f) => {
    if (f.skipped) return [h("span", { class: "text-muted" }, "–"), h("span", { class: "text-muted break-all" }, f.name), "", "",
      h("span", { class: "text-muted" }, "Not copied as a folder. Starred mail keeps its star.")];
    const tick = h("input", { type: "checkbox", checked: f.selected, "aria-label": "Copy " + folderName(f), onchange: refresh });
    ticks.set(f.source, tick);
    const fresh = f.target && !["sent", "drafts", "trash", "junk", "archive", "all"].includes(f.special);
    return [tick, h("span", { class: "break-all" + (f.name === NO_LABEL ? " text-muted" : "") }, folderName(f)), count(f.messages), bytes(f.bytes),
      h("span", { class: "flex flex-wrap items-center gap-1.5" }, f.target_name, fresh && badge("New folder", "info"))];
  });
  const submit = h("button", { class: "btn btn-primary" }, "Start import");
  const shown = h("div", {});
  const node = h("form", { class: "space-y-4" },
    table(["Copy", where, "Messages", "Size", "Goes to"], rows, "There are no folders to copy."),
    h("div", { class: "max-w-xl space-y-1.5" },
      h("div", { class: "flex items-baseline justify-between gap-3" }, total, h("span", { class: "text-[13px] text-muted" }, `${bytes(free)} free`)),
      meter, fits),
    usePacks && h("label", { class: "flex max-w-xl items-start gap-3" }, usePacks,
      h("span", {}, `Let this import add storage packs within this account's budget (at most ${packs.cap} packs a month${packs.storage_price ? `, ${packs.storage_price} each` : ""}). Without it, the import pauses when storage is full.`)),
    shown,
    h("div", { class: "flex flex-wrap gap-2" }, submit, back && button("Back", back), extra));
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    shown.replaceChildren();
    submit.disabled = true;
    submit.setAttribute("aria-busy", "true");
    try {
      await start({ use_packs: Boolean(usePacks?.checked),
        folders: [...ticks].map(([s, t]) => ({ source: s, selected: t.checked })) });
    } catch (e) {
      if (!(e instanceof ApiError)) console.error(e);
      shown.replaceChildren(problem(e));
    } finally {
      submit.disabled = false;
      submit.removeAttribute("aria-busy");
    }
  });
  refresh();
  return section("Choose folders", intro, node);
}

/** Screen 3: progress, problems and the move checklist. Refreshes while it runs. */
async function follow(key, box, call, id) {
  const holder = h("div", {});
  const presets = await call("GET", "/imports/presets").then((p) => p.presets, () => []);
  let failuresOpen = false;
  const draw = async () => {
    const i = await call("GET", "/imports/" + id);
    const preset = presets.find((p) => p.id === i.preset) ?? { label: i.host, help: "", imap_help: "" };
    const label = i.preset === "other" ? i.host : preset.label;
    const act = (done, method, path, body) => async () => {
      await call(method, `/imports/${id}${path}`, body);
      toast(done);
      await draw();
    };
    if (i.kind === "upload" && ["uploading", "reading", "ready"].includes(i.state)) {
      holder.replaceChildren(await before(key, box, call, i, draw));
      return i;
    }
    const upload = i.kind === "upload";
    const active = ACTIVE.includes(i.state);
    const selected = i.folders.filter((f) => f.selected);
    const sum = (k) => selected.reduce((n, f) => n + f[k], 0);
    const kept = upload && i.upload && !i.upload.deleted && i.upload.keep_until;
    const status = upload ? {
      copying: `Copying from ${i.upload.file_name}. You can close this page; the import carries on and the owner is emailed when it is done.`,
      done: ["Finished ", when(i.finished_at), ". The uploaded file was deleted.",
        kept && i.failures > 0 ? [" Messages too large to import can be downloaded until ", when(i.upload.keep_until), "."] : ""],
      failed: i.reason === "expired" ? ["Stopped ", when(i.finished_at), ": the file was kept as long as FayMail keeps uploads, and was deleted. Mail copied so far stays."]
        : ["Stopped ", when(i.finished_at), ". Mail copied so far stays."],
      cancelled: ["Cancelled ", when(i.finished_at), ". The uploaded file was deleted. Mail copied so far stays."],
      paused: "",
    }[i.state] : {
      copying: `Copying from ${label}. You can close this page; the import carries on and the owner is emailed when the first copy is done.`,
      syncing: [`First copy finished. FayMail checks ${label} every 10 minutes for new mail until you finish the move. Last check `, when(i.last_pass_at), "."],
      finishing: "Finishing: one last check for new mail, then the app password is deleted.",
      done: i.reason === "expired" ? ["Stopped ", when(i.finished_at), ": the move was not finished within 14 days of the first copy, so the app password was deleted. Mail copied so far stays."]
        : ["Finished ", when(i.finished_at), ". The app password was deleted."],
      failed: ["Stopped ", when(i.finished_at), ". The app password was deleted. Mail copied so far stays."],
      cancelled: ["Cancelled ", when(i.finished_at), ". The app password was deleted. Mail copied so far stays."],
      paused: "",
    }[i.state];
    const pause = i.state === "paused" && {
      quota: [h("p", {}, "Paused: storage is full. Free some space or raise the limit, then try again. It also carries on by itself when there is room."),
        button("Try again", act("Trying again", "POST", "/resume"), "btn-primary")],
      provider_limit: [h("p", {}, `${label} is limiting how much FayMail may download or how often it may connect. It tries again by itself `, when(i.next_run_at), "."),
        button("Try again now", act("Trying again", "POST", "/resume"))],
      login: [h("p", {}, `${label} refused the app password three times, so FayMail stopped before the account is locked. Create a new app password and enter it here.`),
        preset.help && h("p", {}, external(preset.help, `How to create an app password at ${label}`)), passwordForm(call, id, draw)],
      imap_off: [h("p", {}, `IMAP is turned off for this account at ${label}. Turn it on, then try again.`),
        (preset.imap_help || preset.help) && h("p", {}, external(preset.imap_help || preset.help, `How to turn on IMAP at ${label}`)),
        button("Try again", act("Trying again", "POST", "/resume"), "btn-primary")],
      mailbox: [h("p", {}, "Paused: this mailbox is disabled. Enable it on its page, then try again."), button("Try again", act("Trying again", "POST", "/resume"))],
    }[i.reason];
    const failures = h("div", {});
    const showFailures = async () => {
      const { failures: rows } = await call("GET", `/imports/${id}/failures`);
      const download = (f) => (!upload || f.saved) && button(f.kind === "too_large" ? "Download" : "Download what we got", async () => {
        const blob = await request(key, "GET", `admin/imports/${id}/failures/${f.failure_id}/message`, { raw: true });
        const url = URL.createObjectURL(blob);
        h("a", { href: url, download: `message-${f.uid}.eml` }).click();
        setTimeout(() => URL.revokeObjectURL(url), 10000);
      });
      failures.replaceChildren(h("div", { class: "space-y-3" },
        table(["Folder", "Date", "Subject", "Size", "Problem", ""], rows.map((f) => [
          h("span", { class: "break-words" }, f.folder), f.date ? when(f.date) : "Unknown", f.subject || h("span", { class: "text-muted" }, "No subject"),
          f.size_bytes != null ? h("span", { class: "whitespace-nowrap" }, bytes(f.size_bytes)) : "", f.retry ? badge("Retrying", "info") : h("div", { class: "space-y-1" }, h("p", {}, f.error), details("fail:" + f.failure_id, f.detail)),
          (i.password_kept || upload) && h("div", { class: "flex flex-wrap gap-2" },
            f.kind === "unreadable" && !f.retry && button("Retry", act("Will retry on the next check", "POST", "/retry", { failure_ids: [f.failure_id] })),
            download(f))]), "Nothing failed."),
        upload ? h("p", { class: "hint max-w-xl" }, kept ? ["Too-large messages cannot be imported. Download them until ", when(i.upload.keep_until), "; after that they stay only in your export file."]
          : "Too-large messages cannot be imported. They stay in your export file.")
        : i.password_kept ? h("p", { class: "hint max-w-xl" }, "Download fetches the message from the old server again: the whole message if it hands it over, otherwise its headers. Too-large messages cannot be imported; keep them at the old provider or download them.")
          : h("p", { class: "hint max-w-xl" }, "The app password was deleted, so these can no longer be fetched. Open them at the old provider.")));
    };
    const failedLink = i.failures > 0 && h("button", { type: "button", class: "text-accent underline underline-offset-2 hover:no-underline", "aria-expanded": String(failuresOpen), onclick: async (e) => {
      failuresOpen = !failuresOpen;
      e.currentTarget.setAttribute("aria-expanded", String(failuresOpen));
      if (failuresOpen) await showFailures(); else failures.replaceChildren();
    } }, `${plural(i.failures, "message")} could not be copied`);
    if (failuresOpen && i.failures > 0) await showFailures();
    const mx = i.mx;
    const step = (text, kind) => h("span", { class: "badge w-16 shrink-0 justify-center" + (kind ? " badge-" + kind : "") }, text);
    const checklist = !upload && active && i.first_pass_at && h("div", { class: "max-w-xl space-y-3 border-t border-line pt-4" },
      h("h3", { class: "font-medium" }, "Finish the move"),
      h("ol", { class: "space-y-3" },
        h("li", { class: "flex items-start gap-3" }, mx?.here ? step("Done", "good") : step("To do"),
          h("span", {}, `Point the MX records of ${mx?.domain ?? box.address.split("@")[1]} at ${mx?.expected ?? "this server"}. `,
            h("span", { class: "text-muted" }, mx?.here ? "FayMail sees them now." : mx?.found?.length ? `They name ${mx.found.join(", ")} now.` : "See the Domains page for the record."))),
        h("li", { class: "flex items-start gap-3" }, step("Waiting"),
          h("span", {}, "Give the change a day or two. Mail that still reaches the old provider meanwhile is brought over every 10 minutes.")),
        h("li", { class: "flex items-start gap-3" }, step("Then"),
          h("span", {}, "Finish: one last check, then FayMail deletes the app password.",
            i.password_deleted_by && h("span", { class: "text-muted" }, " If you forget, it does this ", when(i.password_deleted_by), ".")))));
    const fileFailed = upload && i.state === "failed" && i.reason === "file";
    holder.replaceChildren(section("Import from " + origin(i), null,
      h("div", { class: "flex flex-wrap items-center gap-2" }, badge(...STATES[i.state]), i.use_packs && badge("May add storage packs", "info")),
      status && h("p", { class: "max-w-[68ch] text-muted" }, ...[status].flat()),
      pause && h("div", { class: "notice notice-warn max-w-xl space-y-2" }, ...pause, details("pause:" + id, i.detail)),
      fileFailed && h("div", { class: "notice notice-bad max-w-xl space-y-2", role: "alert" }, h("p", {}, i.error), details("file:" + id, i.detail),
        kept ? h("p", {}, "Upload kept until ", when(i.upload.keep_until), " for Try again.") : h("p", {}, "The uploaded file was deleted.")),
      fileFailed && kept && h("div", { class: "flex flex-wrap gap-2" },
        button("Try again", act("Trying again", "POST", "/resume"), "btn-primary"),
        button("Delete the file", async () => {
          if (await confirm({ title: "Delete the uploaded file?", text: "FayMail deletes it now. Mail already copied stays.", action: "Delete the file", danger: true }))
            await act("File deleted", "DELETE", "")();
        }, "btn-danger")),
      active && i.error && i.state !== "paused" && h("div", { class: "max-w-xl space-y-1" },
        h("p", { class: "hint" }, `The last try failed: ${i.error.replace(/\.$/, "")}. FayMail tries again `, when(i.next_run_at), "."), details("last:" + id, i.detail)),
      h("div", { class: "max-w-xl space-y-3" }, selected.map((f) => h("div", { class: "space-y-1" },
        h("div", { class: "flex flex-wrap justify-between gap-x-3" }, h("span", { class: "break-all" }, f.target_name === folderName(f) || f.special === "all" ? f.target_name : `${folderName(f)} → ${f.target_name}`),
          h("span", { class: "text-[13px] text-muted" }, `${count(f.imported)} copied${f.present ? ` · ${count(f.present)} already here` : ""}${f.failed ? ` · ${count(f.failed)} failed` : ""}`)),
        progress(f.imported + f.present + f.failed, i.first_pass_at ? f.imported + f.present + f.failed : f.messages, f.target_name))),
      selected.length > 0 && h("p", { class: "hint" }, `${count(sum("imported"))} copied · ${count(sum("present"))} already here`, failedLink ? " · " : "", failedLink || "",
        ". Imported mail sends no webhooks or push notices.")),
      failures,
      checklist,
      active && h("div", { class: "flex flex-wrap gap-2" },
        !upload && i.first_pass_at && i.state !== "finishing" && button("Finish move", async () => {
          if (await confirm({ title: "Finish the move?", text: `FayMail checks ${label} one last time, then deletes the app password. Mail that reaches ${label} later is not brought over.`, action: "Finish move" }))
            await act("Finishing", "POST", "/finish")();
        }, "btn-primary"),
        button("Cancel import", async () => {
          if (await confirm({ title: "Cancel this import?", text: upload ? "FayMail stops and deletes the uploaded file at once. Mail already copied stays."
            : "FayMail stops and deletes the app password at once. Mail already copied stays.", action: "Cancel import", danger: true }))
            await act("Import cancelled", "DELETE", "")();
        }, "btn-danger"))));
    return i;
  };
  const first = await draw();
  // Follow a running import without reloading the page.
  if (ACTIVE.includes(first.state)) {
    const tick = async () => {
      if (!holder.isConnected) return;
      // Never redraw under someone typing a new password.
      const typing = holder.contains(document.activeElement) && document.activeElement.matches("input, textarea, select");
      // A running upload redraws itself; choosing folders is never redrawn under the person.
      const busy = uploads.has(id) || holder.querySelector("[data-choosing]");
      if (!document.hidden && !typing && !busy) {
        const now = await draw().catch(() => null);
        if (now && !ACTIVE.includes(now.state)) return;
      }
      setTimeout(tick, 4000);
    };
    setTimeout(tick, 4000);
  }
  return holder;
}

/** An upload before copying: sending, reading, or waiting for folders. */
async function before(key, box, call, i, draw) {
  const id = i.import_id;
  const u = i.upload;
  const cancel = (label, text) => button(label, async () => {
    if (await confirm({ title: label + "?", text, action: label, danger: true })) {
      const job = uploads.get(id);
      if (job) job.stopped = true;
      await call("DELETE", `/imports/${id}`);
      toast("Upload deleted");
      await draw();
    }
  }, "btn-danger");
  const then = section("Then", null, h("ol", { class: "max-w-xl list-decimal space-y-1 pl-5 text-muted" },
    h("li", {}, "FayMail reads the file and lists its folders and labels. Nothing is copied yet."),
    h("li", {}, "You choose what to copy, and the copy runs in the background."),
    h("li", {}, "The file is deleted when the import ends, or 7 days after a failure.")));
  if (i.state === "uploading") {
    const job = uploads.get(id);
    if (!job) return h("div", {}, resumeForm(key, box, call, i, draw), then);
    const amount = h("span", { class: "font-medium" });
    const left = h("span", { class: "text-[13px] text-muted" });
    const meter = progress(0, 1, "Upload");
    const pause = button(job.paused ? "Carry on" : "Pause", () => {
      job.paused = !job.paused;
      pause.textContent = job.paused ? "Carry on" : "Pause";
    });
    const failed = h("div", {});
    const update = () => {
      amount.textContent = `${bytes(job.sent)} of ${bytes(job.total)}`;
      meter.value = job.total ? job.sent / job.total : 1;
      const rate = (job.sent - job.from) / Math.max((Date.now() - job.started) / 1000, 1);
      const secs = rate > 0 ? (job.total - job.sent) / rate : 0;
      left.textContent = job.paused ? "Paused" : rate > 0 && job.sent > job.from ? (secs < 90 ? "About a minute left" : `About ${Math.round(secs / 60)} minutes left`) : "";
      if (job.error) failed.replaceChildren(problem(job.error));
    };
    const listener = () => {
      if (!amount.isConnected) return job.listeners.delete(listener);
      if (!uploads.has(id)) { job.listeners.delete(listener); draw(); return; }
      update();
    };
    job.listeners.add(listener);
    update();
    return h("div", {}, section("Uploading " + u.file_name, "Keep this tab open until the upload finishes. If it closes, open this page and choose the same file: the upload carries on where it stopped.",
      h("div", { class: "max-w-xl space-y-1.5" }, h("div", { class: "flex flex-wrap items-baseline justify-between gap-x-3" }, amount, left), meter),
      failed,
      h("div", { class: "flex flex-wrap gap-2" }, pause, cancel("Cancel upload", "FayMail stops the upload and deletes what arrived."))), then);
  }
  if (i.state === "reading") {
    return h("div", {}, section("Reading " + u.file_name, "FayMail is listing the folders and labels in the file. Nothing is copied yet. You can close this page.",
      h("progress", { class: "meter", "aria-label": "Reading the file" }),
      h("div", { class: "flex flex-wrap gap-2" }, cancel("Delete the file", "FayMail stops and deletes the uploaded file."))), then);
  }
  const preview = { folders: i.folders, storage: i.storage ?? { free_bytes: 0, packs: null } };
  const node = choose(preview, {
    where: "In the file",
    intro: `${u.file_name} holds ${plural(u.messages, "message")}. Each folder or label lands in the folder shown. A message with several labels is copied once, into the first.`
      + (u.skipped_entries ? ` ${plural(u.skipped_entries, "part")} of the file could not be read and ${u.skipped_entries === 1 ? "is" : "are"} left out.` : ""),
    start: async (body) => {
      await call("POST", `/imports/${id}/start`, body);
      toast("Import started");
      await draw();
    },
    extra: cancel("Delete the file", "FayMail deletes the uploaded file. Nothing was copied yet."),
  });
  node.dataset.choosing = "true";
  return node;
}

/** After the tab closed: choose the same file again to send the rest. */
function resumeForm(key, box, call, i, draw) {
  const u = i.upload;
  const { input, node: picker } = filePicker("imp-again");
  const shown = h("div", {});
  const submit = h("button", { class: "btn btn-primary" }, "Carry on");
  const node = h("form", { class: "max-w-md space-y-4" },
    h("div", { class: "space-y-1.5" }, h("label", { for: "imp-again", class: "block font-medium" }, "The same file"), picker,
      h("p", { class: "hint" }, `${u.file_name}, ${bytes(u.size_bytes)}. ${bytes(u.received_bytes)} arrived so far.`)),
    shown, h("div", { class: "flex flex-wrap gap-2" }, submit, button("Cancel upload", async () => {
      if (await confirm({ title: "Cancel upload?", text: "FayMail deletes what arrived.", action: "Cancel upload", danger: true })) {
        await call("DELETE", `/imports/${i.import_id}`);
        toast("Upload deleted");
        await draw();
      }
    }, "btn-danger")));
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    const file = input.files[0];
    shown.replaceChildren();
    if (!file || file.name !== u.file_name || file.size !== u.size_bytes) {
      shown.replaceChildren(h("p", { class: "notice notice-bad", role: "alert" }, `Choose ${u.file_name} (${bytes(u.size_bytes)}), the file this upload started with.`));
      return;
    }
    submit.disabled = true;
    try {
      const made = await call("POST", `/mailboxes/${box.mailbox_id}/uploads`,
        { file_name: file.name, size_bytes: file.size, first_sha256: await sha256(file.slice(0, CHUNK)) });
      if (made.import_id !== i.import_id) throw new ApiError(409, "upload_not_receiving");
      stopped.delete(i.import_id);
      send(key, made, file);
      await draw();
    } catch (e) {
      if (!(e instanceof ApiError)) console.error(e);
      shown.replaceChildren(problem(e));
      submit.disabled = false;
    }
  });
  if (stopped.has(i.import_id)) shown.replaceChildren(problem(stopped.get(i.import_id)));
  return section("Upload " + u.file_name, "The upload stopped before the whole file arrived. Choose the same file and it carries on where it stopped. An upload left alone for 2 days is deleted.", node);
}

function passwordForm(call, id, draw) {
  const pass = field({ label: "New app password", name: "password", type: "password", required: true, autocomplete: "off" });
  const shown = h("div", {});
  const submit = h("button", { class: "btn btn-primary" }, "Save and try again");
  const node = h("form", { class: "max-w-md space-y-3" }, pass, shown, submit);
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    shown.replaceChildren();
    submit.disabled = true;
    submit.setAttribute("aria-busy", "true");
    try {
      await call("PUT", `/imports/${id}/password`, { password: new FormData(node).get("password") });
      toast("Password saved. The import carries on.");
      await draw();
    } catch (e) {
      if (!(e instanceof ApiError)) console.error(e);
      shown.replaceChildren(problem(e));
    } finally {
      submit.disabled = false;
      submit.removeAttribute("aria-busy");
    }
  });
  return node;
}
