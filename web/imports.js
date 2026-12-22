// Importing mail from another provider: start, preview, follow and finish.
import { ApiError, badge, button, bytes, confirm, field, h, page, request, section, table, toast, when } from "./ui.js";

const ACTIVE = ["copying", "syncing", "finishing", "paused"];
const STATES = {
  copying: ["Copying", "info"], syncing: ["Keeping in step", "good"], finishing: ["Finishing", "info"],
  paused: ["Paused", "warn"], done: ["Finished", "good"], failed: ["Stopped", "bad"], cancelled: ["Cancelled", ""],
};
const count = (n) => Number(n).toLocaleString();
const plural = (n, one, many = one + "s") => `${count(n)} ${n === 1 ? one : many}`;
const external = (href, text) => h("a", { href, target: "_blank", rel: "noopener noreferrer" }, text);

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
  return section("Import mail", running ? null : "Copy mail from Gmail, Yahoo, iCloud and other providers with an app password. Folders, dates and read state come along. Nothing changes at the old provider.",
    running && h("div", { class: "max-w-xl space-y-2" },
      h("div", { class: "flex flex-wrap items-center gap-2" }, badge(...STATES[running.state]), h("span", {}, "From ", h("span", { class: "font-medium break-all" }, running.username))),
      progress(totals(running).done, totals(running).all, "Import progress"),
      h("p", { class: "hint" }, running.first_pass_at ? ["First copy finished ", when(running.first_pass_at), ". New mail is brought over every 10 minutes until you finish the move."]
        : `${count(totals(running).done)} of about ${count(totals(running).all)} messages handled.`)),
    h("a", { class: "btn" + (running ? "" : " btn-primary"), href: running ? `${href}/${running.import_id}` : href }, running ? "View import" : "Start an import"),
    past.length > 0 && table(["From", "Result", "Copied", "Ended"], past.map((i) => [
      h("a", { class: "break-all", href: `${href}/${i.import_id}` }, i.username), badge(...STATES[i.state]),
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
  const start = (values) => holder.replaceChildren(startForm(presets.presets, values, async (source) => {
    const preview = await call("POST", `/mailboxes/${box.mailbox_id}/imports/check`, source);
    holder.replaceChildren(choose(box, presets.presets, source, preview, () => start(source), async (body) => {
      const made = await call("POST", `/mailboxes/${box.mailbox_id}/imports`, body);
      toast("Import started");
      location.hash = `${base}mailboxes/${box.mailbox_id}/import/${made.import_id}`.slice(1);
    }));
    window.scrollTo(0, 0);
  }));
  start({ preset: "gmail" });
  return { node: page("Import mail into " + box.address, back, holder) };
}

/** Screen 1: where the mail is now. */
function startForm(presets, values, check) {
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
  return section("Where is the mail now?", "FayMail signs in over IMAP, copies folders, dates and read state, and skips anything already here. It only reads: nothing is changed or deleted at the old provider.", node);
}

/** Screen 2: which folders, and whether they fit. */
function choose(box, presets, source, preview, back, start) {
  const label = source.preset === "other" ? source.host : presets.find((p) => p.id === source.preset)?.label;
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
    const tick = h("input", { type: "checkbox", checked: f.selected, "aria-label": "Copy " + f.name, onchange: refresh });
    ticks.set(f.source, tick);
    const fresh = f.target && !["sent", "drafts", "trash", "junk", "archive", "all"].includes(f.special);
    return [tick, h("span", { class: "break-all" }, f.name), count(f.messages), bytes(f.bytes),
      h("span", { class: "flex flex-wrap items-center gap-1.5" }, f.target_name, fresh && badge("New folder", "info"))];
  });
  const submit = h("button", { class: "btn btn-primary" }, "Start import");
  const shown = h("div", {});
  const node = h("form", { class: "space-y-4" },
    table(["Copy", `At ${label}`, "Messages", "Size", "Goes to"], rows, "The old mailbox has no folders to copy."),
    h("div", { class: "max-w-xl space-y-1.5" },
      h("div", { class: "flex items-baseline justify-between gap-3" }, total, h("span", { class: "text-[13px] text-muted" }, `${bytes(free)} free`)),
      meter, fits),
    usePacks && h("label", { class: "flex max-w-xl items-start gap-3" }, usePacks,
      h("span", {}, `Let this import add storage packs within this account's budget (at most ${packs.cap} packs a month${packs.storage_price ? `, ${packs.storage_price} each` : ""}). Without it, the import pauses when storage is full.`)),
    shown,
    h("div", { class: "flex flex-wrap gap-2" }, submit, button("Back", back)));
  node.addEventListener("submit", async (event) => {
    event.preventDefault();
    shown.replaceChildren();
    submit.disabled = true;
    submit.setAttribute("aria-busy", "true");
    try {
      await start({ ...source, use_packs: Boolean(usePacks?.checked),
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
  return section("Choose folders", `Signed in as ${source.username}. Each folder lands in the folder shown. A message in several folders or labels is copied once, into the first.`, node);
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
    const active = ACTIVE.includes(i.state);
    const selected = i.folders.filter((f) => f.selected);
    const sum = (k) => selected.reduce((n, f) => n + f[k], 0);
    const status = {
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
      const download = (f) => button(f.kind === "too_large" ? "Download" : "Download what we got", async () => {
        const blob = await request(key, "GET", `admin/imports/${id}/failures/${f.failure_id}/message`, { raw: true });
        const url = URL.createObjectURL(blob);
        h("a", { href: url, download: `message-${f.uid}.eml` }).click();
        setTimeout(() => URL.revokeObjectURL(url), 10000);
      });
      failures.replaceChildren(h("div", { class: "space-y-3" },
        table(["Folder", "Date", "Subject", "Size", "Problem", ""], rows.map((f) => [
          h("span", { class: "break-words" }, f.folder), f.date ? when(f.date) : "Unknown", f.subject || h("span", { class: "text-muted" }, "No subject"),
          f.size_bytes != null ? h("span", { class: "whitespace-nowrap" }, bytes(f.size_bytes)) : "", f.retry ? badge("Retrying", "info") : h("div", { class: "space-y-1" }, h("p", {}, f.error), details("fail:" + f.failure_id, f.detail)),
          i.password_kept && h("div", { class: "flex flex-wrap gap-2" },
            f.kind === "unreadable" && !f.retry && button("Retry", act("Will retry on the next check", "POST", "/retry", { failure_ids: [f.failure_id] })),
            download(f))]), "Nothing failed."),
        i.password_kept ? h("p", { class: "hint max-w-xl" }, "Download fetches the message from the old server again: the whole message if it hands it over, otherwise its headers. Too-large messages cannot be imported; keep them at the old provider or download them.")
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
    const checklist = active && i.first_pass_at && h("div", { class: "max-w-xl space-y-3 border-t border-line pt-4" },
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
    holder.replaceChildren(section("Import from " + i.username, null,
      h("div", { class: "flex flex-wrap items-center gap-2" }, badge(...STATES[i.state]), i.use_packs && badge("May add storage packs", "info")),
      status && h("p", { class: "max-w-[68ch] text-muted" }, ...[status].flat()),
      pause && h("div", { class: "notice notice-warn max-w-xl space-y-2" }, ...pause, details("pause:" + id, i.detail)),
      active && i.error && i.state !== "paused" && h("div", { class: "max-w-xl space-y-1" },
        h("p", { class: "hint" }, `The last try failed: ${i.error.replace(/\.$/, "")}. FayMail tries again `, when(i.next_run_at), "."), details("last:" + id, i.detail)),
      h("div", { class: "max-w-xl space-y-3" }, selected.map((f) => h("div", { class: "space-y-1" },
        h("div", { class: "flex flex-wrap justify-between gap-x-3" }, h("span", { class: "break-all" }, f.target_name === f.name || f.special === "all" ? f.target_name : `${f.name} → ${f.target_name}`),
          h("span", { class: "text-[13px] text-muted" }, `${count(f.imported)} copied${f.present ? ` · ${count(f.present)} already here` : ""}${f.failed ? ` · ${count(f.failed)} failed` : ""}`)),
        progress(f.imported + f.present + f.failed, i.first_pass_at ? f.imported + f.present + f.failed : f.messages, f.target_name))),
      h("p", { class: "hint" }, `${count(sum("imported"))} copied · ${count(sum("present"))} already here`, failedLink ? " · " : "", failedLink || "",
        ". Imported mail sends no webhooks or push notices.")),
      failures,
      checklist,
      active && h("div", { class: "flex flex-wrap gap-2" },
        i.first_pass_at && i.state !== "finishing" && button("Finish move", async () => {
          if (await confirm({ title: "Finish the move?", text: `FayMail checks ${label} one last time, then deletes the app password. Mail that reaches ${label} later is not brought over.`, action: "Finish move" }))
            await act("Finishing", "POST", "/finish")();
        }, "btn-primary"),
        button("Cancel import", async () => {
          if (await confirm({ title: "Cancel this import?", text: "FayMail stops and deletes the app password at once. Mail already copied stays.", action: "Cancel import", danger: true }))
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
      if (!document.hidden && !typing) {
        const now = await draw().catch(() => null);
        if (now && !ACTIVE.includes(now.state)) return;
      }
      setTimeout(tick, 4000);
    };
    setTimeout(tick, 4000);
  }
  return holder;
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
