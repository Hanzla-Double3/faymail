// Sign-in, navigation and the page frame.
import { adminViews } from "./admin.js";
import { mailNav, mailViews, onFolders, onPush } from "./mail.js";
import { platformViews } from "./platform.js";
import { ApiError, badge, bones, busy, button, confirm, disclosure, field, form, h, icon, page, request, secret, section, session, toast } from "./ui.js";

const root = document.getElementById("app");
const SECTIONS = [
  ["overview", "Overview", "home"], ["domains", "Domains", "globe"], ["mailboxes", "Mailboxes", "box"],
  ["keys", "Keys", "key"], ["people", "People", "users"], ["sending", "Sending", "send"], ["notifications", "Notifications", "bell"],
  ["activity", "Activity", "list"], ["server", "Server", "server"],
];

/** Read and send keys for the same mailbox appear as one mailbox. One key can be both. */
function mailboxes() {
  const found = new Map();
  for (const key of session.keys.filter((k) => k.mailbox_id)) {
    const box = found.get(key.mailbox_id) ?? { id: key.mailbox_id, address: key.address };
    const both = key.scope === "mail:read_send";
    if (both || key.scope === "mail:send") box.send ??= key;
    // Prefer the read key that can also register for push.
    if (key.scope !== "mail:send" && (!box.read || key.push_register)) box.read = key;
    found.set(key.mailbox_id, box);
  }
  return [...found.values()].sort((a, b) => a.address.localeCompare(b.address));
}
const PLATFORM = [["overview", "Overview", "home"], ["tenants", "Tenants", "list"], ["settings", "Settings", "key"]];
/** Public facts about this server: hosted or self-hosted, and IMAP. */
let info = { mode: "self-hosted", name: "FayMail" };
const platforms = () => session.keys.filter((k) => k.scope === "platform");
const tenants = () => [...new Map(session.keys.filter((k) => k.scope === "admin").map((k) => [k.tenant_id, k])).values()];

function landing(key) {
  if (key?.scope === "platform") return `#/platform/${key.key_id}/overview`;
  if (key?.scope === "admin") return `#/admin/${key.tenant_id}/overview`;
  if (key) return `#/mail/${key.mailbox_id}/${key.scope === "mail:send" ? "sent" : "inbox"}`;
  return "#/signin";
}

async function reload() {
  session.keys = (await request(null, "GET", "session")).keys;
}

export async function signIn(token) {
  // Platform keys open the console and have their own session route.
  const path = token.trim().startsWith("fp_") ? "platform/session" : "session";
  const key = await request(null, "POST", path, { headers: { Authorization: "Bearer " + token.trim() } });
  await reload();
  return key;
}

async function signOut(keys) {
  for (const key of keys) await request(key, "DELETE", "session");
  await reload();
  go(landing(session.keys[0]));
}

session.onEnd = (key) => {
  if (!session.keys.includes(key)) return;
  session.keys = session.keys.filter((k) => k !== key);
  toast(`The session for ${key.address ?? key.tenant} has ended. Sign in again.`);
  // Another key may still open this page. If none does, render moves on.
  current?.stop?.();
  current = null;
  render();
};

function go(hash) {
  if (location.hash === hash) render();
  else location.hash = hash;
}

const brand = (title) => h("div", { class: "mb-6 flex items-center gap-2.5" }, h("img", { src: "/icon.svg", alt: "", class: "size-7" }),
  h("h1", { tabindex: "-1" }, title));
const centered = (...children) => h("main", { class: "grid min-h-dvh place-items-center px-5 py-10" }, h("div", { class: "w-full max-w-sm" }, children));

/** Keeps a resend button disabled for a minute after a code went out, counting down. */
function cooldown(button, seconds = 60) {
  const label = button.textContent;
  const tick = () => {
    if (!button.isConnected && seconds < 60) return;
    button.disabled = seconds > 0;
    button.textContent = seconds > 0 ? `${label} (${seconds}s)` : label;
    if (seconds-- > 0) setTimeout(tick, 1000);
  };
  tick();
  return button;
}

/**
 * The second step: a code sent by email, or a backup code where `backup` allows.
 * `step` is what the server answered: the challenge, and where the code went or why it did not.
 */
function codeForm(step, { action, backup, save, resend }) {
  const fallback = backup ? " Enter one of your backup codes instead." : " Try again later.";
  const note = step.sent_to ? `We sent a 6-digit code to ${step.sent_to}. It works for 10 minutes.`
    : step.reason === "too_many_codes" ? "Too many codes were sent in the last hour, so no new one was sent." + fallback
    : "This server can't send the code right now." + fallback;
  const node = h("div", { class: "space-y-4" },
    h("p", { class: "text-muted", role: "status" }, note),
    form({ wide: true, action,
      fields: [field({ label: backup ? "Code or backup code" : "Code", name: "code", required: true, maxlength: "64",
        autocomplete: "one-time-code", inputmode: backup ? "text" : "numeric", spellcheck: "false", autocapitalize: "off",
        hint: backup ? "A backup code looks like abcde-fghjk. Each one works once." : null })],
      extra: resend && step.reason !== "too_many_codes" && cooldown(h("button", { type: "button", class: "btn", onclick: (e) => busy(e.currentTarget, resend) }, "Send a new code")),
      save: ({ code }) => save(step.challenge, code.trim()) }));
  // A pasted "123 456" or "123-456" becomes 123456; backup codes keep their dash.
  node.querySelector("input").addEventListener("input", (e) => {
    const digits = e.target.value.replace(/[\s-]/g, "");
    if (/^\d{6}$/.test(digits)) e.target.value = digits;
  });
  queueMicrotask(() => node.querySelector("input")?.focus());
  return node;
}

/** Signs in after the code: a session for each account the person opens. */
function signInCode(step, email, password) {
  const node = codeForm(step, { action: "Verify", backup: true,
    save: async (challenge, code) => {
      const { keys, backup_codes_left: left } = await request(null, "POST", "signin/code", { body: { challenge, code } });
      await reload();
      if (left !== undefined) toast(left ? `Backup code used. ${left} left. You can make new ones in Your account.` : "That was your last backup code. Make new ones in Your account.");
      go(landing(keys[0]));
    },
    resend: async () => {
      const again = await request(null, "POST", "signin", { body: { email, password } });
      if (again.two_factor) node.replaceWith(signInCode(again.two_factor, email, password));
    } });
  node.append(h("button", { type: "button", class: "text-accent text-[13px]", onclick: () => render() }, "Use a different account"));
  return node;
}

function passwordForm(action) {
  const holder = h("div");
  holder.append(form({ wide: true, action,
    fields: [
      field({ label: "Email", name: "email", type: "email", required: true, autocomplete: "username", spellcheck: "false" }),
      field({ label: "Password", name: "password", type: "password", required: true, autocomplete: "current-password" })],
    extra: h("a", { class: "self-center px-1 text-[13px]", href: "#/forgot" }, "Forgot password?"),
    save: async ({ email, password }) => {
      email = email.trim();
      const result = await request(null, "POST", "signin", { body: { email, password } });
      // Two-step sign-in: the password was right, now the code.
      if (result.two_factor) return holder.replaceChildren(signInCode(result.two_factor, email, password));
      await reload();
      go(landing(result.keys[0]));
    } }));
  return holder;
}

/** Pasting a key: for servers that still allow it, until everyone has a password. */
function keyForm(first) {
  return form({ wide: true, action: first ? "Sign in" : "Add key",
    fields: [field({ label: "API key", name: "token", type: "password", required: true, autocomplete: "off", spellcheck: "false",
      placeholder: "fm_…", hint: "An admin key opens tenant settings. Mailbox keys open the inbox or sending. A platform key opens the console. The key is exchanged for a 12-hour session and is not stored in this browser." })],
    save: async ({ token }) => go(landing(await signIn(token))) });
}

/** A secondary way in, folded away under a link. */
function other(label, body) {
  const panel = h("div", { class: "mt-4", hidden: true }, body);
  const toggle = h("button", { type: "button", class: "text-accent text-[13px]", "aria-expanded": "false", onclick: () => {
    panel.hidden = !panel.hidden;
    toggle.setAttribute("aria-expanded", String(!panel.hidden));
    if (!panel.hidden) panel.querySelector("input")?.focus();
  } }, label);
  return h("div", { class: "mt-5" }, toggle, panel);
}

function signInView() {
  const first = !session.keys.length;
  const hosted = info.mode === "saas";
  const keys = info.key_signin !== false;
  if (!first) return page("Add another account", h("div", { class: "max-w-md space-y-2" },
    h("p", { class: "mb-4 text-muted" }, "Sign in with another email to open its accounts here too. Both stay signed in."),
    passwordForm("Add account"), keys && other("Use an API key instead", keyForm(false))));
  return centered(brand(`Sign in to ${info.name}`),
    passwordForm("Sign in"),
    h("div", { class: "mt-6 border-t border-line pt-1" },
      keys && other("Sign in with an API key", keyForm(true))),
    hosted && info.signups_open && h("p", { class: "mt-6" }, "No account yet? ", h("a", { href: "/" }, "Sign up")));
}

/** A set-password link from an invitation or a reset. */
async function passwordView(token) {
  let email;
  try {
    ({ email } = await request(null, "POST", "password/link", { body: { token } }));
  } catch (e) {
    return centered(brand("This link did not work"), h("p", { class: "mb-6 text-muted" }, e.message),
      h("a", { class: "btn", href: "#/forgot" }, "Ask for a new link"));
  }
  return centered(brand("Choose a password"),
    h("p", { class: "mb-6 text-muted" }, "For ", h("strong", { class: "font-medium text-ink" }, email), ". Choosing a password signs you out on other devices."),
    form({ wide: true, action: "Save and sign in",
      fields: [
        h("input", { type: "email", name: "username", value: email, autocomplete: "username", hidden: true }),
        field({ label: "New password", name: "password", type: "password", required: true, minlength: "12", maxlength: "128", autocomplete: "new-password",
          hint: "At least 12 characters. A few unrelated words are easy to remember and hard to guess." }),
        field({ label: "Repeat it", name: "again", type: "password", required: true, autocomplete: "new-password" })],
      save: async ({ password, again }) => {
        if (password !== again) throw new ApiError(400, "passwords_differ");
        const { keys, two_factor } = await request(null, "POST", "password", { body: { token, password } });
        history.replaceState(null, "", "#/");
        await reload();
        toast(two_factor ? "Password saved. Sign in with it and a code." : "Password saved");
        go(keys.length ? landing(session.keys[0]) : "#/signin");
      } }));
}

function forgotView() {
  const done = h("div", { class: "notice", role: "status", hidden: true });
  const body = form({ wide: true, action: "Email me a link",
    fields: [field({ label: "Email", name: "email", type: "email", required: true, autocomplete: "username" })],
    save: async ({ email }) => {
      await request(null, "POST", "password/forgot", { body: { email: email.trim() } });
      body.hidden = true;
      done.hidden = false;
      done.textContent = `If ${email.trim()} can sign in here, a link to choose a new password is on its way. It works once, within an hour.`;
    } });
  return centered(brand("Reset your password"),
    h("p", { class: "mb-6 text-muted" }, "We'll email you a link to choose a new password."),
    body, done, h("p", { class: "mt-6 text-[13px]" }, h("a", { href: "#/signin" }, "Back to sign in")));
}

/** The signed-in person's own settings. Pasted keys have none. */
async function accountView() {
  let me, key;
  for (const k of session.keys) {
    try {
      me = await request(k, "GET", "account");
      key = k;
      break;
    } catch (e) {
      if (e.code !== "not_a_person") throw e;
    }
  }
  if (!me) return page("Your account", h("p", { class: "max-w-[68ch] text-muted" },
    "You signed in with a pasted key, which has no account settings. Sign out and sign in with your email and password to change them."));
  const mailbox = session.keys.some((k) => k.address === me.email);
  return page("Your account",
    h("p", { class: "-mt-5 mb-6 max-w-[68ch] text-muted" }, "Signed in as ", h("strong", { class: "font-medium text-ink" }, me.email),
      me.password_set_at && `. Password last changed ${new Date(me.password_set_at).toLocaleDateString()}.`),
    h("div", { class: "columns" },
      section("Password", mailbox ? "This password also signs in mail apps for this mailbox. Changing it signs you out everywhere, mail apps included at their next sign-in." : "Changing it signs you out on other devices.",
        form({ wide: true, action: "Change password", fields: [
          h("input", { type: "email", name: "username", value: me.email, autocomplete: "username", hidden: true }),
          field({ label: "Current password", name: "current", type: "password", required: true, autocomplete: "current-password" }),
          field({ label: "New password", name: "password", type: "password", required: true, minlength: "12", maxlength: "128", autocomplete: "new-password",
            hint: "At least 12 characters." }),
          field({ label: "Repeat it", name: "again", type: "password", required: true, autocomplete: "new-password" })],
        save: async ({ current, password, again }, node) => {
          if (password !== again) throw new ApiError(400, "passwords_differ");
          await request(key, "PUT", "account/password", { body: { current, password } });
          node.reset();
          await reload();
          toast("Password changed. Other devices are signed out.");
        } })),
      section("Recovery address", "Password reset links go here instead of to your sign-in address. Changing it tells the old address.",
        form({ wide: true, action: "Save recovery address", fields: [
          field({ label: "Recovery address", name: "recovery", type: "email", value: me.recovery_email ?? "", autocomplete: "email",
            hint: me.recovery_email ? "Leave empty to send reset links to your sign-in address." : "None yet, so reset links go to your sign-in address." }),
          field({ label: "Current password", name: "password", type: "password", required: true, autocomplete: "current-password" })],
        save: async ({ recovery, password }, node) => {
          await request(key, "PUT", "account/recovery", { body: { password, recovery_email: recovery.trim() || null } });
          node.querySelector("[name=password]").value = "";
          toast("Recovery address saved");
          render();
        } })),
      twoFactorSection(key, me)));
}

/** Ten single-use codes, shown once, with ways to keep them. */
function backupCodes(codes, title) {
  const text = codes.join("\n");
  const download = () => {
    const a = h("a", { href: URL.createObjectURL(new Blob([`${info.name} backup codes\n\n${text}\n`], { type: "text/plain" })), download: "backup-codes.txt" });
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  };
  return h("div", { class: "notice notice-good space-y-3", role: "status" },
    h("div", {}, h("h3", {}, title), h("p", { class: "mt-1" }, "Keep these somewhere safe, away from your password. Each one signs you in once if you can't get a code. They are not shown again.")),
    h("ol", { class: "code grid grid-cols-2 gap-x-6 gap-y-1 rounded bg-canvas p-3 select-all" }, codes.map((c) => h("li", {}, c))),
    h("div", { class: "flex flex-wrap gap-2" },
      button("Copy", async () => { await navigator.clipboard.writeText(text); toast("Copied"); }, "", "copy"),
      button("Download", async () => download()),
      button("Done", async () => render(), "btn-primary")));
}

function twoFactorSection(key, me) {
  const tf = me.two_factor;
  const body = h("div", { class: "space-y-4" });
  const password = () => [h("input", { type: "email", name: "username", value: me.email, autocomplete: "username", hidden: true }),
    field({ label: "Current password", name: "password", type: "password", required: true, autocomplete: "current-password" })];
  if (tf.enabled) {
    body.append(h("p", { class: "flex flex-wrap items-center gap-2" }, badge("On", "good"),
      tf.backup_codes_left ? `${tf.backup_codes_left} of 10 backup codes left.` : "No backup codes left. Make new ones."),
    form({ wide: true, action: "Make new backup codes", fields: password(),
      extra: h("button", { type: "button", class: "btn btn-danger", onclick: async (e) => {
        const node = e.currentTarget.form, pw = node.querySelector("[name=password]");
        if (!pw.reportValidity()) return;
        if (!await confirm({ title: "Turn off two-step sign-in?", danger: true, action: "Turn off",
          text: "Signing in will need only your password. Your backup codes stop working." })) return;
        await busy(e.currentTarget, async () => {
          await request(key, "DELETE", "account/two-factor", { body: { password: pw.value } });
          toast("Two-step sign-in is off");
          render();
        });
      } }, "Turn off"),
      save: async ({ password }) => {
        const { backup_codes } = await request(key, "POST", "account/backup-codes", { body: { password } });
        body.replaceChildren(backupCodes(backup_codes, "New backup codes"));
      } }));
  } else if (!tf.available) {
    body.append(h("p", { class: "text-muted" }, "This server can't send email, so two-step sign-in is not available."));
  } else {
    body.append(form({ wide: true, action: "Turn on", fields: password(),
      save: async ({ password }) => {
        const start = async () => {
          const step = await request(key, "POST", "account/two-factor/start", { body: { password } });
          body.replaceChildren(codeForm(step, { action: "Confirm", backup: false, resend: start,
            save: async (challenge, code) => {
              const { backup_codes } = await request(key, "POST", "account/two-factor", { body: { challenge, code } });
              body.replaceChildren(backupCodes(backup_codes, "Two-step sign-in is on"));
            } }));
        };
        await start();
      } }));
  }
  return section("Two-step sign-in", `After your password, enter a code we email to ${me.recovery_email ?? me.email}. It protects dashboard sign-in only: mail apps keep using your password.`, body);
}

/** An operator's invite, for the one address it names: the normal sign-up while it is closed to others. */
function inviteView(token) {
  const page = centered(brand("Create your account"),
    h("p", { class: "mb-6 text-muted" }, "Enter the email address you were invited with. We send it a link to finish and choose a password."),
    form({ wide: true, action: "Continue",
      fields: [field({ label: "Your email", name: "email", type: "email", required: true, autocomplete: "email" })],
      save: async ({ email }) => {
        try {
          await request(null, "POST", "signup", { body: { email: email.trim(), invite: token } });
        } catch (e) {
          throw e.code === "signups_closed" ? new ApiError(403, "invite_refused") : e;
        }
        const sent = h("div", { tabindex: "-1" }, brand("Check your inbox"),
          h("p", { class: "text-muted" }, "We sent a link to ", h("strong", { class: "font-medium text-ink" }, email.trim()), ". It works once, within an hour."));
        page.replaceWith(centered(sent));
        sent.focus();
      } }),
    // The policies that the public pages link to in their footer.
    info.legal_links?.length > 0 && h("nav", { class: "mt-8 flex flex-wrap items-center gap-x-5 gap-y-2 text-[13px] text-muted", "aria-label": "Policies" },
      info.legal_links.map((l) => h("a", { href: l.url }, l.label))));
  return page;
}

/** The link from a sign-up email: name the account and choose a password, or confirm an existing one. */
async function joinView(token) {
  let email, has_password;
  try {
    ({ email, has_password } = await request(null, "POST", "signup/link", { body: { token } }));
  } catch (e) {
    return centered(brand("This link did not work"), h("p", { class: "mb-6 text-muted" }, e.message),
      h("a", { class: "btn", href: "/" }, "Sign up again"));
  }
  const password = has_password
    ? [field({ label: "Your password", name: "password", type: "password", required: true, autocomplete: "current-password",
        hint: `${email} already signs in here. The new account opens with the same password.` })]
    : [field({ label: "Password", name: "password", type: "password", required: true, minlength: "12", maxlength: "128", autocomplete: "new-password",
        hint: "At least 12 characters. A few unrelated words are easy to remember and hard to guess." }),
      field({ label: "Repeat it", name: "again", type: "password", required: true, autocomplete: "new-password" })];
  return centered(brand("Create your account"),
    h("p", { class: "mb-6 text-muted" }, "Your email ", h("strong", { class: "font-medium text-ink" }, email),
      " is confirmed. Name the account; your company or project name works well."),
    form({ wide: true, action: "Create account",
      fields: [
        h("input", { type: "email", name: "username", value: email, autocomplete: "username", hidden: true }),
        field({ label: "Account name", name: "name", required: true, maxlength: "120", autocomplete: "organization" }),
        ...password],
      save: async ({ name, password, again }) => {
        if (!has_password && password !== again) throw new ApiError(400, "passwords_differ");
        const made = await request(null, "POST", "signup/complete", { body: { token, name: name.trim(), password } });
        await reload();
        const key = session.keys.find((k) => k.tenant_id === made.tenant_id && k.scope === "admin");
        go(landing(key));
      } }));
}

function sidebar(path) {
  const link = (href, label, name) =>
    h("a", { class: "nav", href, "aria-current": path.startsWith(href) && "page" }, icon(name), h("span", { class: "truncate" }, label));
  const group = (title, links) => h("div", { class: "mt-5" },
    h("h2", { class: "mb-1 truncate px-2.5 text-[13px] font-medium text-muted", title }, title), links);
  // Each mailbox folds away, remembered in this browser. The open one always shows.
  const boxes = mailboxes().map((box) => h("div", { class: "mt-5" },
    disclosure("box:" + box.id, box.address, mailNav(box, path), { open: path.split("/")[2] === box.id })));
  const admin = tenants().map((key) =>
    group(key.tenant, SECTIONS.filter(([id]) => id !== "server" || info.mode !== "saas").map(([id, label, name]) => link(`#/admin/${key.tenant_id}/${id}`, label, name))));
  const consoles = platforms().slice(0, 1).map((key) =>
    group("Platform", PLATFORM.map(([id, label, name]) => link(`#/platform/${key.key_id}/${id}`, label, name))));
  return h("div", { class: "flex h-full flex-col overflow-y-auto px-3 py-4" },
    h("div", { class: "flex items-center gap-2 px-2.5 font-semibold" }, h("img", { src: "/icon.svg", alt: "", class: "size-5" }), info.name),
    h("nav", { "aria-label": "Main", class: "flex-1" }, consoles, boxes, admin),
    h("div", { class: "mt-5 space-y-0.5 border-t border-line pt-3" },
      link("#/account", "Your account", "user"),
      link("#/signin", "Add another account", "plus"),
      h("button", { class: "nav w-full", onclick: async () => {
        if (await confirm({ title: "Sign out?", text: "This ends the session for every key in this browser. The keys keep working.", action: "Sign out" }))
          signOut(session.keys).catch((e) => toast(e.message));
      } }, icon("out"), "Sign out")));
}

let current, turn = 0;

/** Shown on every page of a paused account, with the way back. */
function pauseBanner(key) {
  const p = key?.paused;
  if (!p) return null;
  const date = (v) => new Date(v).toLocaleDateString(undefined, { day: "numeric", month: "long", year: "numeric" });
  const kept = p.deletes_at ? `Unless you upgrade, the account and its mail are deleted on ${date(p.deletes_at)}.` : "Nothing is deleted.";
  const text = p.reading
    ? `${kept} Mail keeps arriving and you can read it until ${date(p.reading_until)}. Upgrade to send again.`
    : `${kept} Reading and new mail are paused too. Upgrade to get everything back.`;
  return h("div", { class: "border-b border-line bg-warn-tint px-6 py-3 md:px-12", role: "status" },
    h("div", { class: "flex max-w-5xl flex-wrap items-center gap-x-6 gap-y-2" },
      h("p", { class: "min-w-0 flex-1 basis-72" },
        h("span", { class: "block font-medium" }, "Your free trial has ended. Sending is paused."),
        h("span", { class: "text-muted" }, text)),
      p.upgrade_url
        ? h("a", { class: "btn btn-primary", href: p.upgrade_url, target: "_blank", rel: "noopener" }, "Upgrade")
        : h("span", { class: "text-muted" }, "Contact the service to upgrade.")));
}

/** Shown on every page while sending is held for bounces, complaints or by the operator. */
function holdBanner(key) {
  const held = key?.sending_held;
  if (!held) return null;
  const why = {
    bounces: `${held.bounces} of the ${held.recipients} recipients in the last 7 days bounced.`,
    complaints: `${held.complaints} of the ${held.recipients} recipients in the last 7 days marked your mail as spam.`,
    provider: "Our sending provider paused mail from this account because of its delivery record.",
  }[held.reason] ?? "The service has held sending for this account.";
  return h("div", { class: "border-b border-line bg-bad-tint px-6 py-3 md:px-12", role: "status" },
    h("p", { class: "max-w-5xl" },
      h("span", { class: "block font-medium" }, held.urgent_allowed
        ? "Normal mail is held. Urgent sends, such as sign-in codes, still go out."
        : "Sending is held. Mail keeps arriving and you can still read it."),
      h("span", { class: "text-muted" }, `${why} Mail already waiting is not lost: it goes out when sending is released. New ${held.urgent_allowed ? "normal " : ""}mail is refused until then. Remove addresses that bounce, then contact the service to release sending.`)));
}

/** Draws the sidebar again, for the open page and new folder counts. */
function redrawNav() {
  const path = location.hash || "";
  for (const nav of document.querySelectorAll("aside, dialog.drawer")) {
    const old = nav.firstElementChild;
    if (!old) continue;
    const fresh = sidebar(path), top = old.scrollTop;
    old.replaceWith(fresh);
    fresh.scrollTop = top;
  }
}
onFolders(redrawNav);

function frame(path, content, banner) {
  const menu = h("button", { class: "btn btn-quiet", "aria-label": "Open menu", onclick: () => {
    // In-page moves change the address without drawing the frame again.
    const drawer = h("dialog", { class: "drawer", "aria-label": "Menu" }, sidebar(location.hash || path));
    drawer.addEventListener("click", (e) => { if (e.target === drawer || e.target.closest("a")) drawer.close(); });
    drawer.addEventListener("close", () => drawer.remove());
    document.body.append(drawer);
    drawer.showModal();
  } }, icon("menu"));
  root.replaceChildren(h("div", { class: "flex h-dvh flex-col md:flex-row" },
    h("aside", { class: "hidden w-60 shrink-0 border-r border-line bg-side md:block" }, sidebar(path)),
    h("header", { class: "flex h-12 shrink-0 items-center gap-1 border-b border-line bg-side px-2 md:hidden" }, menu,
      h("span", { class: "font-semibold" }, info.name)),
    h("main", { class: "min-h-0 min-w-0 flex-1 overflow-y-auto" }, h("div", { "data-banner": "" }, banner), h("div", { "data-page": "" }, content))));
}

async function render() {
  const mine = ++turn;
  const path = location.hash || landing(session.keys[0]);
  const [, area, owner, name, ...rest] = path.split("/").map(decodeURIComponent);
  if (area === "join" && owner) {
    current?.stop?.();
    current = null;
    const node = await joinView(owner);
    root.replaceChildren(node);
    document.title = `Create your account · ${info.name}`;
    return node.querySelector("input:not([hidden])")?.focus();
  }
  if (area === "invite" && owner) {
    current?.stop?.();
    current = null;
    const node = inviteView(owner);
    root.replaceChildren(node);
    document.title = `Create your account · ${info.name}`;
    return node.querySelector("input")?.focus();
  }
  if ((area === "password" && owner) || area === "forgot") {
    current?.stop?.();
    current = null;
    const node = area === "forgot" ? forgotView() : await passwordView(owner);
    if (mine !== turn) return;
    root.replaceChildren(node);
    document.title = `${node.querySelector("h1").textContent} · ${info.name}`;
    return (node.querySelector("input:not([hidden])") ?? node.querySelector("h1")).focus();
  }
  if (area === "account" && session.keys.length) {
    current?.stop?.();
    current = { id: "account" };
    frame(path, bones());
    let node;
    try {
      node = await accountView();
    } catch (e) {
      node = page("This page could not load", h("p", { class: "mb-4 text-muted" }, e.message), button("Try again", render));
    }
    if (mine !== turn) return;
    root.querySelector("[data-page]").replaceChildren(node);
    document.title = `Your account · ${info.name}`;
    return node.querySelector("h1")?.focus({ preventScroll: true });
  }
  const box = area === "mail" && mailboxes().find((b) => b.id === owner);
  const key = area === "admin" && tenants().find((k) => k.tenant_id === owner);
  const platform = area === "platform" && platforms().find((k) => k.key_id === owner);
  const opens = box && (name === "inbox" ? box.read : box.send);
  const view = opens ? mailViews[name] : key ? adminViews[name] : platform ? platformViews[name] : null;

  // Moving within a view keeps its scroll position and loaded data.
  const id = `${area}/${owner}/${name}`;
  if (view && current?.id === id && current.update) {
    redrawNav();
    return current.update(rest);
  }
  current?.stop?.();
  current = { id };

  if (!view) {
    if (area !== "signin" && session.keys.length) return go(landing(session.keys[0]));
    const node = signInView();
    if (session.keys.length) frame(path, node); else root.replaceChildren(node);
    document.title = `Sign in · ${info.name}`;
    return node.querySelector("input").focus();
  }
  frame(path, bones(), [pauseBanner(opens || key), holdBanner(opens || key)]);
  let result;
  try {
    result = await view(opens ? box : key || platform, rest, { reload: render, info, signIn: async (token) => go(landing(await signIn(token))) });
  } catch (e) {
    if (!(e instanceof ApiError)) console.error(e);
    result = { node: page("This page could not load", h("p", { class: "mb-4 text-muted" }, e.message), button("Try again", render)) };
  }
  if (mine !== turn) return result.stop?.();
  current = { id, ...result };
  root.querySelector("[data-page]").replaceChildren(result.node);
  const title = result.node.querySelector("h1");
  document.title = `${title?.textContent ?? info.name} · ${box?.address ?? (key || platform).tenant}`;
  title?.focus({ preventScroll: true });
}

addEventListener("hashchange", render);
navigator.serviceWorker?.addEventListener("message", ({ data }) => data.open ? go(data.open) : onPush(data));

try {
  info = await fetch("/v1/info").then((r) => r.json()).catch(() => info);
  await reload();
  render();
} catch (e) {
  root.replaceChildren(page("FayMail is not available", h("p", { class: "mb-4 text-muted" }, e.message),
    h("button", { class: "btn", onclick: () => location.reload() }, "Try again")));
}
