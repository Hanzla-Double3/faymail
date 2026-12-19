// Sign-in, navigation and the page frame.
import { adminViews } from "./admin.js";
import { mailViews, onPush } from "./mail.js";
import { ApiError, bones, button, confirm, field, form, h, icon, page, request, session, toast } from "./ui.js";

const root = document.getElementById("app");
const SECTIONS = [
  ["overview", "Overview", "home"], ["domains", "Domains", "globe"], ["mailboxes", "Mailboxes", "box"],
  ["keys", "Keys", "key"], ["sending", "Sending", "send"], ["notifications", "Notifications", "bell"],
  ["activity", "Activity", "list"],
];

/** Read and send keys for the same mailbox appear as one mailbox. */
function mailboxes() {
  const found = new Map();
  for (const key of session.keys.filter((k) => k.mailbox_id)) {
    const box = found.get(key.mailbox_id) ?? { id: key.mailbox_id, address: key.address };
    if (key.scope === "mail:send") box.send ??= key;
    // Prefer the read key that can also register for push.
    else if (!box.read || key.push_register) box.read = key;
    found.set(key.mailbox_id, box);
  }
  return [...found.values()].sort((a, b) => a.address.localeCompare(b.address));
}
const tenants = () => [...new Map(session.keys.filter((k) => k.scope === "admin").map((k) => [k.tenant_id, k])).values()];

function landing(key) {
  if (key?.scope === "admin") return `#/admin/${key.tenant_id}/overview`;
  if (key) return `#/mail/${key.mailbox_id}/${key.scope === "mail:send" ? "sent" : "inbox"}`;
  return "#/signin";
}

async function reload() {
  session.keys = (await request(null, "GET", "session")).keys;
}

export async function signIn(token) {
  const key = await request(null, "POST", "session", { headers: { Authorization: "Bearer " + token.trim() } });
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
  toast(`The session for ${key.address ?? key.tenant} has ended. Sign in again with a valid key.`);
  // Another key may still open this page. If none does, render moves on.
  current?.stop?.();
  current = null;
  render();
};

function go(hash) {
  if (location.hash === hash) render();
  else location.hash = hash;
}

function signInView() {
  const first = !session.keys.length;
  const body = form({
    wide: true,
    action: first ? "Sign in" : "Add key",
    fields: [field({ label: "API key", name: "token", type: "password", required: true, autocomplete: "off", spellcheck: "false",
      placeholder: "fm_…", hint: "An admin key opens tenant settings. Mailbox keys open the inbox or sending." })],
    save: async ({ token }) => {
      const key = await signIn(token);
      go(landing(key));
    },
  });
  if (!first) return page("Add another key", h("div", { class: "max-w-md" }, body));
  return h("main", { class: "grid min-h-dvh place-items-center px-5 py-10" }, h("div", { class: "w-full max-w-sm" },
    h("div", { class: "mb-6 flex items-center gap-2.5" }, h("img", { src: "/icon.svg", alt: "", class: "size-7" }),
      h("h1", { tabindex: "-1" }, "Sign in to FayMail")),
    body,
    h("p", { class: "hint mt-6" }, "The key is exchanged for a 12-hour session and is not stored in this browser. Ask your admin for a key if you do not have one.")));
}

function sidebar(path) {
  const link = (href, label, name) =>
    h("a", { class: "nav", href, "aria-current": path.startsWith(href) && "page" }, icon(name), h("span", { class: "truncate" }, label));
  const group = (title, links) => h("div", { class: "mt-5" },
    h("h2", { class: "mb-1 truncate px-2.5 text-[13px] font-medium text-muted", title }, title), links);
  const boxes = mailboxes().map((box) => group(box.address, [
    box.send && link(`#/mail/${box.id}/compose`, "Compose", "edit"),
    box.read && link(`#/mail/${box.id}/inbox`, "Inbox", "box"),
    box.send && link(`#/mail/${box.id}/sent`, "Sent", "send"),
  ].filter(Boolean)));
  const admin = tenants().map((key) =>
    group(key.tenant, SECTIONS.map(([id, label, name]) => link(`#/admin/${key.tenant_id}/${id}`, label, name))));
  return h("div", { class: "flex h-full flex-col overflow-y-auto px-3 py-4" },
    h("div", { class: "flex items-center gap-2 px-2.5 font-semibold" }, h("img", { src: "/icon.svg", alt: "", class: "size-5" }), "FayMail"),
    h("nav", { "aria-label": "Main", class: "flex-1" }, boxes, admin),
    h("div", { class: "mt-5 space-y-0.5 border-t border-line pt-3" },
      link("#/signin", "Add another key", "plus"),
      h("button", { class: "nav w-full", onclick: async () => {
        if (await confirm({ title: "Sign out?", text: "This ends the session for every key in this browser. The keys keep working.", action: "Sign out" }))
          signOut(session.keys).catch((e) => toast(e.message));
      } }, icon("out"), "Sign out")));
}

let current, turn = 0;

function frame(path, content) {
  const menu = h("button", { class: "btn btn-quiet", "aria-label": "Open menu", onclick: () => {
    const drawer = h("dialog", { class: "drawer", "aria-label": "Menu" }, sidebar(path));
    drawer.addEventListener("click", (e) => { if (e.target === drawer || e.target.closest("a")) drawer.close(); });
    drawer.addEventListener("close", () => drawer.remove());
    document.body.append(drawer);
    drawer.showModal();
  } }, icon("menu"));
  root.replaceChildren(h("div", { class: "flex h-dvh flex-col md:flex-row" },
    h("aside", { class: "hidden w-60 shrink-0 border-r border-line bg-side md:block" }, sidebar(path)),
    h("header", { class: "flex h-12 shrink-0 items-center gap-1 border-b border-line bg-side px-2 md:hidden" }, menu,
      h("span", { class: "font-semibold" }, "FayMail")),
    h("main", { class: "min-h-0 min-w-0 flex-1 overflow-y-auto" }, content)));
}

async function render() {
  const mine = ++turn;
  const path = location.hash || landing(session.keys[0]);
  const [, area, owner, name, ...rest] = path.split("/").map(decodeURIComponent);
  const box = area === "mail" && mailboxes().find((b) => b.id === owner);
  const key = area === "admin" && tenants().find((k) => k.tenant_id === owner);
  const opens = box && (name === "inbox" ? box.read : box.send);
  const view = opens ? mailViews[name] : key ? adminViews[name] : null;

  // Moving within a view keeps its scroll position and loaded data.
  const id = `${area}/${owner}/${name}`;
  if (view && current?.id === id && current.update) return current.update(rest);
  current?.stop?.();
  current = { id };

  if (!view) {
    if (area !== "signin" && session.keys.length) return go(landing(session.keys[0]));
    const node = signInView();
    if (session.keys.length) frame(path, node); else root.replaceChildren(node);
    document.title = "Sign in · FayMail";
    return node.querySelector("input").focus();
  }
  frame(path, bones());
  let result;
  try {
    result = await view(opens ? box : key, rest, { reload: render, signIn: async (token) => go(landing(await signIn(token))) });
  } catch (e) {
    if (!(e instanceof ApiError)) console.error(e);
    result = { node: page("This page could not load", h("p", { class: "mb-4 text-muted" }, e.message), button("Try again", render)) };
  }
  if (mine !== turn) return result.stop?.();
  current = { id, ...result };
  root.querySelector("main").replaceChildren(result.node);
  const title = result.node.querySelector("h1");
  document.title = `${title?.textContent ?? "FayMail"} · ${box?.address ?? key.tenant}`;
  title?.focus({ preventScroll: true });
}

addEventListener("hashchange", render);
navigator.serviceWorker?.addEventListener("message", ({ data }) => data.open ? go(data.open) : onPush(data));

try {
  await reload();
  render();
} catch (e) {
  root.replaceChildren(page("FayMail is not available", h("p", { class: "mb-4 text-muted" }, e.message),
    h("button", { class: "btn", onclick: () => location.reload() }, "Try again")));
}
