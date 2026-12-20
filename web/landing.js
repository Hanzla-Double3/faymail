// The product page in hosted mode. Plans and sign-up state come from /v1/info.
import { h, bytes } from "/ui.js";

// Dashboard links from before the product page moved the app to /app.
if (location.hash.startsWith("#/")) location.replace("/app" + location.hash);

const $ = (selector) => document.querySelector(selector);
const $$ = (selector) => document.querySelectorAll(selector);

function plan(title, lead, allowance, primary) {
  const row = (label, value) => h("li", { class: "flex justify-between gap-4 border-b border-line py-2.5 last:border-0" },
    h("span", { class: "text-muted" }, label), h("span", { class: "font-medium" }, value));
  const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;
  return h("article", { class: "plan" + (primary ? " plan-primary" : "") },
    h("h3", { class: "text-base" }, title),
    h("p", { class: "mt-1 text-muted" }, lead),
    h("ul", { class: "mt-5" },
      row("Storage", bytes(allowance.quota_bytes)),
      row("Sending", `${allowance.daily_recipients.toLocaleString()} recipients a day`),
      allowance.monthly_recipients != null && row("Each month", `${allowance.monthly_recipients.toLocaleString()} recipients`),
      row("Mailboxes", count(allowance.mailboxes, "mailbox", "mailboxes")),
      row("Domains", count(allowance.domains, "domain", "domains"))));
}

/** A card the operator wrote. The button leads to its link or to the sign-up form. */
function priced(p) {
  const button = h("a", { class: "btn mt-6 w-full justify-center" + (p.highlight ? " btn-primary" : ""), href: p.url || "#signup" },
    p.button || "Get started");
  if (!p.url) button.addEventListener("click", (event) => {
    event.preventDefault();
    $("#signup").scrollIntoView({ behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth", block: "center" });
    $("#email").focus({ preventScroll: true });
  });
  return h("article", { class: "plan flex flex-col" + (p.highlight ? " plan-primary" : "") },
    h("h3", { class: "text-base" }, p.name),
    h("p", { class: "mt-3 flex items-baseline gap-1.5" },
      h("span", { class: "text-3xl font-semibold tracking-tight" }, p.price),
      p.period && h("span", { class: "text-muted" }, p.period)),
    p.summary && h("p", { class: "mt-2 text-muted" }, p.summary),
    h("ul", { class: "mt-5 flex-1" }, (p.features || []).map((f) =>
      h("li", { class: "flex gap-2.5 border-b border-line py-2.5 last:border-0" },
        h("span", { class: "text-accent", "aria-hidden": "true" }, "✓"), h("span", {}, f)))),
    button);
}

function render(info) {
  const name = info.name || "FayMail";
  for (const node of $$("[data-name]")) node.textContent = name;
  document.title = `${name} · Professional email on your own domain`;
  $("[data-runs-on]").hidden = name === "FayMail";
  if (info.imap) {
    for (const node of $$("[data-imap-feature]")) node.hidden = false;
  }
  const plans = $("[data-plans]");
  for (const link of info.legal_links || []) $("[data-legal]").append(h("a", { href: link.url }, link.label));
  if (info.plans?.length) {
    $("[data-plans-title]").textContent = "Plans";
    $("[data-plans-intro]").textContent = info.plans_note || "Limits apply to your whole account.";
    plans.className = "mt-10 grid gap-5 " + (info.plans.length >= 3 ? "md:grid-cols-2 lg:grid-cols-3" : "md:grid-cols-2");
    if (info.plans.length === 4) plans.classList.replace("lg:grid-cols-3", "lg:grid-cols-4");
    plans.append(...info.plans.map(priced));
  }
  const cards = [];
  if (info.trial) {
    const after = info.free ? "then the free allowance" : "then your account pauses until a plan is arranged";
    cards.push(plan(`${info.trial_days}-day trial`, `Everything below, ${after}.`, info.trial, true));
  }
  if (info.free) cards.push(plan("Free", "For small projects, for as long as you like.", info.free, !info.trial));
  if (!info.plans?.length) plans.append(...cards);
  if (!info.signups_open) {
    $("[data-cta]").disabled = true;
    $("#email").disabled = true;
    $("[data-note]").textContent = "Sign-ups are closed right now. Existing accounts can still sign in.";
  } else if (!info.trial) {
    $("[data-cta]").textContent = "Create free account";
  }
}

async function submit(event) {
  event.preventDefault();
  const form = event.currentTarget;
  const input = $("#email");
  const error = $("[data-error]");
  const button = $("[data-cta]");
  const email = input.value.trim();
  error.hidden = true;
  input.removeAttribute("aria-invalid");
  if (!input.checkValidity() || !email.includes(".")) {
    error.textContent = "Enter the email address you want to sign up with.";
    error.hidden = false;
    input.setAttribute("aria-invalid", "true");
    input.focus();
    return;
  }
  button.disabled = true;
  try {
    const res = await fetch("/v1/signup", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ email }),
    });
    if (res.status === 202) {
      form.hidden = true;
      $("[data-sent-to]").textContent = email;
      const sent = $("#sent");
      sent.hidden = false;
      sent.focus();
      return;
    }
    const code = (await res.json().catch(() => ({}))).error;
    error.textContent = {
      invalid_request: "That does not look like an email address.",
      signups_closed: "Sign-ups are closed right now.",
      too_many_links: "Too many links were requested. Try again in an hour.",
      system_mail_unavailable: "We cannot send email right now. Try again later.",
    }[code] ?? "Something went wrong. Try again.";
    error.hidden = false;
  } catch {
    error.textContent = "Could not reach the server. Check your connection and try again.";
    error.hidden = false;
  } finally {
    button.disabled = false;
  }
}

$("#signup").addEventListener("submit", submit);
fetch("/v1/info").then((r) => r.json()).then(render).catch(() => {
  $("[data-note]").textContent = "Could not load sign-up details. Refresh to try again.";
});
