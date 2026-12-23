// The operator's overview: counts per UTC day across every account. Charts are
// plain SVG, and the Table view shows the same numbers.
import { bytes, field, h, page, request, section, table, toast } from "./ui.js";

const DAY = 86400000;
const PRESETS = [7, 30, 90];
const iso = (time) => new Date(time).toISOString().slice(0, 10);
const shown = (day, year) => new Date(day).toLocaleDateString(undefined, { timeZone: "UTC", day: "numeric", month: "short", year: year ? "numeric" : undefined });
const num = (n) => n.toLocaleString();
const compact = (n) => n < 10000 ? num(n) : n.toLocaleString(undefined, { notation: "compact" });
const sum = (list) => list.reduce((a, b) => a + b, 0);

function duration(s) {
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  const hours = Math.floor(s / 3600), minutes = Math.floor(s % 3600 / 60);
  return hours >= 48 ? `${Math.floor(hours / 24)} days` : minutes ? `${hours} h ${minutes} min` : `${hours} h`;
}

/** Colors s1 to s5 are in app.src.css, checked for color-blind readers in this order. */
const CHARTS = [
  { title: "Sends", text: "Messages by outcome, on the day they were due.", wide: true, series: [
    ["Accepted", "s1", (d) => d.sends.accepted], ["Failed", "s2", (d) => d.sends.failed], ["Cancelled", "s3", (d) => d.sends.cancelled],
    ["Unknown", "s4", (d) => d.sends.unknown], ["Waiting", "s5", (d) => d.sends.waiting]] },
  { title: "Hard bounces", text: "Recipients whose address refused mail for good.", series: [["Hard bounces", "s1", (d) => d.hard_bounces]] },
  { title: "Spam complaints", text: "Recipients who marked a message as spam.", series: [["Complaints", "s1", (d) => d.complaints]] },
  { title: "Queue depth", text: "Most messages waiting at once, checked every minute.", peak: true, series: [["Most waiting", "s1", (d) => d.queue_peak]] },
  { title: "Queue wait", text: "The longest a due message had been waiting.", peak: true, time: true, series: [["Longest wait", "s1", (d) => d.queue_peak_seconds]] },
  { title: "Failed sign-ins", text: "Wrong passwords, codes and unknown addresses.", series: [
    ["Dashboard", "s1", (d) => d.failed_signins?.web], ["IMAP", "s5", (d) => d.failed_signins?.imap], ["SMTP", "s4", (d) => d.failed_signins?.smtp]] },
  { title: "Failed notifications", text: "Given up after every retry.", series: [
    ["Push", "s1", (d) => d.failed_notifications.push], ["Webhook", "s5", (d) => d.failed_notifications.webhook]] },
];

function svg(tag, props, ...children) {
  const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [name, value] of Object.entries(props)) node.setAttribute(name, value);
  node.append(...children);
  return node;
}

/** The top of the axis: a round number whose half is round too. */
function ceiling(max, time) {
  if (time) return [60, 120, 600, 1200, 3600, 7200, 14400, 28800, 43200, 86400, 172800].find((n) => n >= max) ?? Math.ceil(max / 172800) * 172800;
  if (max <= 2) return 2;
  const unit = 10 ** Math.floor(Math.log10(max));
  return [1, 2, 4, 6, 8, 10].map((n) => n * unit).find((n) => n >= max && n % 2 === 0);
}

/** A column whose top corners are rounded only where the stack ends. */
function column(x, y, width, height, round, name) {
  const r = round ? Math.min(4, width / 2, height) : 0;
  return svg("path", { class: name, d: `M${x} ${y + height}V${y + r}q0 ${-r} ${r} ${-r}h${width - 2 * r}q${r} 0 ${r} ${r}V${y + height}z` });
}

function plot({ title, series, time }, days) {
  const HEIGHT = 168, TOP = 8, BOTTOM = 24;
  const show = time ? duration : num;
  const totals = days.map((d) => sum(series.map(([, , get]) => get(d) ?? 0)));
  const top = ceiling(Math.max(...totals), time);
  const tip = h("div", { class: "tip", role: "status", hidden: true });
  const node = h("div", { class: "relative" }, tip);
  let chosen = null, width = 0, slot = 0, left = 0, mark;

  function choose(i) {
    chosen = i;
    tip.hidden = i == null;
    mark?.classList.toggle("invisible", i == null);
    if (i == null) return;
    const known = series.some(([, , get]) => get(days[i]) != null);
    tip.replaceChildren(h("p", { class: "text-muted" }, shown(days[i].day, true)),
      ...known ? series.map(([label, color, get]) => h("p", { class: "flex items-center gap-2" },
        series.length > 1 && h("span", { class: `h-0.5 w-3 ${color}` }), h("strong", { class: "font-semibold" }, show(get(days[i]))),
        h("span", { class: "text-muted" }, label))) : [h("p", {}, "Not recorded")]);
    mark.setAttribute("x", left + i * slot);
    // Beside the day, on the side with room, so it never covers the column.
    const after = left + (i + 1) * slot + 6, before = left + i * slot - tip.offsetWidth - 6;
    tip.style.left = `${after + tip.offsetWidth <= width ? after : Math.max(0, before)}px`;
  }

  function draw() {
    const tick = (n) => time ? duration(n) : compact(n);
    left = Math.max(...[top, top / 2].map((n) => tick(n).length)) * 6.5 + 10;
    slot = (width - left) / days.length;
    const plotted = HEIGHT - TOP - BOTTOM, y = (n) => TOP + plotted * (1 - n / top);
    const bar = Math.min(24, Math.max(slot - 2, slot * 0.6));
    mark = svg("rect", { class: "fill-hover invisible", y: TOP, width: slot, height: plotted });
    const every = Math.ceil(days.length / Math.max(1, Math.floor((width - left) / 72)));
    const drawing = svg("svg", { width, height: HEIGHT, tabindex: "0", role: "img", class: "block max-w-full touch-pan-y",
      "aria-label": `${title}, ${shown(days[0].day)} to ${shown(days.at(-1).day)}. Arrow keys read each day. The Table view lists every number.` },
      mark,
      ...[0, top / 2, top].flatMap((n) => [
        svg("path", { class: n ? "stroke-line" : "stroke-field", d: `M${left} ${Math.round(y(n)) + 0.5}H${width}` }),
        svg("text", { class: "axis", x: left - 8, y: y(n) + 4, "text-anchor": "end" }, tick(n))]),
      ...days.flatMap((d, i) => {
        let from = y(0);
        const parts = series.map(([, color, get]) => [color, (get(d) ?? 0) / top * plotted]).filter(([, size]) => size > 0);
        return parts.map(([color, size], at) => {
          // Two pixels between parts, but a small count never disappears.
          const last = at === parts.length - 1, drawn = Math.max(1.5, size - (at ? 2 : 0));
          const base = from - (at ? 2 : 0);
          from = base - drawn;
          return column(left + i * slot + (slot - bar) / 2, from, bar, drawn, last, color);
        });
      }),
      ...days.flatMap((d, i) => (days.length - 1 - i) % every ? [] : [
        svg("text", { class: "axis", x: Math.min(width - 1, left + (i + 0.5) * slot + (i === days.length - 1 ? slot / 2 : 0)), y: HEIGHT - 6,
          "text-anchor": i === days.length - 1 ? "end" : i * slot < 20 ? "start" : "middle" }, shown(d.day))]));
    const at = (event) => {
      const i = Math.floor((event.clientX - drawing.getBoundingClientRect().left - left) / slot);
      choose(i >= 0 && i < days.length ? i : null);
    };
    drawing.addEventListener("pointermove", at);
    drawing.addEventListener("pointerdown", at);
    drawing.addEventListener("pointerleave", () => choose(null));
    drawing.addEventListener("focus", () => drawing.matches(":focus-visible") && choose(chosen ?? days.length - 1));
    drawing.addEventListener("blur", () => choose(null));
    drawing.addEventListener("keydown", (event) => {
      const now = chosen ?? days.length - 1;
      const next = { ArrowLeft: now - 1, ArrowRight: now + 1, Home: 0, End: days.length - 1 }[event.key];
      if (event.key === "Escape") return choose(null);
      if (next == null) return;
      event.preventDefault();
      choose(Math.max(0, Math.min(days.length - 1, next)));
    });
    // A new width replaces the chart. Whoever reads it by keyboard stays on their day.
    const old = node.querySelector("svg"), reading = old && old === document.activeElement, day = chosen;
    old?.remove();
    node.prepend(drawing);
    choose(null);
    if (reading) {
      drawing.focus();
      choose(day);
    }
  }

  const watch = new ResizeObserver(([entry]) => {
    const next = Math.floor(entry.contentRect.width);
    if (!next || next === width) return;
    width = next;
    draw();
  });
  watch.observe(node);
  return node;
}

function chart(c, days, asTable) {
  const show = c.time ? duration : num;
  const values = c.series.map(([, , get]) => days.map(get).filter((n) => n != null));
  const totals = values.map((list) => c.peak ? Math.max(0, ...list) : sum(list));
  const known = values.some((list) => list.length), any = totals.some((n) => n > 0);
  const legend = any && h("ul", { class: "flex flex-wrap gap-x-5 gap-y-1" }, c.series.map(([label, color], i) =>
    h("li", { class: "flex items-center gap-2" }, c.series.length > 1 && h("span", { class: `size-2.5 rounded-xs ${color}` }),
      h("span", { class: "text-muted" }, c.series.length > 1 ? label : c.peak ? "Highest" : "Total"), h("strong", { class: "font-semibold" }, show(totals[i])))));
  const body = !known ? h("p", { class: "text-muted" }, "Not recorded for these days.")
    : !any ? h("p", { class: "text-muted" }, "None in this period.")
    : asTable ? numbers(c, days, show) : plot(c, days);
  return h("section", { class: "min-w-0 space-y-3" + (c.wide ? " lg:col-span-2" : "") },
    h("div", {}, h("h2", {}, c.title), h("p", { class: "text-muted" }, c.text)), legend, body);
}

/** Newest day first, in a box that scrolls so 90 days stay manageable. */
const numbers = (c, days, show) => h("div", { class: "numbers", tabindex: "0", role: "region", "aria-label": `${c.title} per day` }, h("table", {},
  h("thead", {}, h("tr", {}, ["Day", ...c.series.map(([label]) => label)].map((t) => h("th", { scope: "col" }, t)))),
  h("tbody", {}, days.toReversed().map((d) => h("tr", {}, h("th", { scope: "row" }, shown(d.day)),
    c.series.map(([, , get]) => h("td", {}, get(d) == null ? "–" : show(get(d)))))))));

function storage(s, base) {
  const rest = s.accounts - s.largest.length;
  return h("section", { class: "space-y-3" },
    h("div", {}, h("h2", {}, "Storage per account"), h("p", { class: "text-muted" },
      `${bytes(s.used_bytes)} in ${num(s.accounts)} ${s.accounts === 1 ? "account" : "accounts"} now.${rest > 0 ? " The ten largest are listed." : ""}`)),
    table(["Account", "Used", "Limit", "Share"], s.largest.map((t) => {
      const value = t.quota_bytes > 0 ? t.used_bytes / t.quota_bytes : 1;
      return [h("a", { class: "break-all", href: `${base}/tenants/${t.tenant_id}` }, t.name), bytes(t.used_bytes), bytes(t.quota_bytes),
        h("span", { class: "flex min-w-0 flex-1 items-center gap-3" },
          h("progress", { class: "meter max-w-60" + (value >= 0.95 ? " meter-full" : ""), max: "1", value: Math.min(value, 1), "aria-label": `${t.name} storage` }),
          h("span", { class: "w-10 shrink-0 text-right tabular-nums" }, `${Math.round(value * 100)}%`))];
    }), "No accounts yet."),
    rest > 0 && h("p", {}, h("a", { href: `${base}/tenants` }, "All tenants")));
}

export async function overview(key, rest) {
  const base = `#/platform/${key.key_id}`;
  const today = () => iso(Date.now());
  const isDay = (d) => /^\d{4}-\d\d-\d\d$/.test(d ?? "");
  const range = ([a, b]) => {
    if (isDay(a) && isDay(b)) return { from: a, to: b };
    const days = PRESETS.includes(Number(a)) ? Number(a) : 30;
    return { from: iso(Date.now() - (days - 1) * DAY), to: today(), days };
  };
  const load = ({ from, to }) => request(key, "GET", `platform/overview?from=${from}&to=${to}`);
  let asTable = false, turn = 0, picked = range(rest), data = await load(picked);
  const controls = h("div", { class: "mb-8 flex flex-wrap items-end gap-x-6 gap-y-4" });
  const body = h("div", { class: "transition-opacity duration-150" });

  function draw() {
    const { now, days } = data;
    const preset = (n) => h("a", { class: "btn", href: `${base}/overview/${n}`, "aria-current": picked.days === n && "true" }, `${n} days`);
    const mode = (label, on) => h("button", { type: "button", class: "btn", "aria-pressed": String(asTable === on),
      onclick: () => { asTable = on; draw(); controls.querySelector("button[aria-pressed=true]").focus(); } }, label);
    const day = (label, name, value) => h("div", { class: "w-36" }, field({ label, name, type: "date", required: true, value, max: today() }));
    controls.replaceChildren(
      h("div", { class: "choices", role: "group", "aria-label": "Period" }, PRESETS.map(preset)),
      h("form", { class: "flex flex-wrap items-end gap-3", onsubmit: (event) => {
        event.preventDefault();
        const { from, to } = Object.fromEntries(new FormData(event.target));
        if (to < from) return toast("The first day must be before the last.");
        if ((new Date(to) - new Date(from)) / DAY > 91) return toast("Choose at most 92 days.");
        location.hash = `${base}/overview/${from}/${to}`;
      } }, day("From", "from", picked.from), day("To", "to", picked.to), h("button", { class: "btn h-9" }, "Show")),
      h("div", { class: "choices", role: "group", "aria-label": "Show as" }, mode("Charts", false), mode("Table", true)));
    const fact = (label, value, hint) => h("div", {}, h("dt", { class: "text-muted" }, label), h("dd", { class: "text-xl font-semibold" }, value), hint && h("dd", { class: "hint" }, hint));
    body.replaceChildren(
      h("div", { class: "grid grid-cols-1 gap-10 lg:grid-cols-2" }, CHARTS.map((c) => chart(c, days, asTable))),
      h("p", { class: "hint mt-6" }, "Days are in UTC. ",
        data.recording_since && data.recording_since > data.from && `Queue and sign-in numbers were first recorded on ${shown(data.recording_since, true)}. `,
        "Finished sends and notifications are deleted after the server's retention period and then leave these counts."),
      h("div", { class: "mt-10" }, storage(data.storage, base)));
    facts.replaceChildren(
      fact("Waiting to leave", num(now.due), now.due ? `Oldest due ${duration(now.oldest_due_seconds)} ago` : "Nothing is late"),
      fact("Scheduled", num(now.scheduled), "Due later"),
      fact("Unknown outcome", num(now.unknown), "All dates; an account admin decides"));
  }
  const facts = h("dl", { class: "grid grid-cols-2 gap-x-6 gap-y-5 sm:grid-cols-3" });
  draw();
  return { node: page("Overview", section("Right now", "Across all dates, whatever period is chosen below.", facts), h("div", { class: "mt-10" }, controls, body)),
    // The old numbers stay, dimmed, until the new ones arrive.
    async update(next) {
      const mine = ++turn, wanted = range(next);
      body.classList.add("opacity-50");
      try {
        const fresh = await load(wanted);
        if (mine !== turn) return;
        [picked, data] = [wanted, fresh];
        draw();
      } catch (e) {
        toast(e.message);
      } finally {
        if (mine === turn) body.classList.remove("opacity-50");
      }
    } };
}
