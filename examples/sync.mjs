// Node 20+. Set FAYMAIL_URL and FAYMAIL_KEY. Use a separate cursor per mailbox.
import { readFile, rename, writeFile } from "node:fs/promises";

const { FAYMAIL_URL, FAYMAIL_KEY, FAYMAIL_STATE: state = "faymail.cursor" } = process.env;
if (!FAYMAIL_URL || !FAYMAIL_KEY) throw new Error("Set FAYMAIL_URL and FAYMAIL_KEY");

async function call(path, data) {
  const response = await fetch(`${FAYMAIL_URL.replace(/\/+$/, "")}/v1/${path}`, {
    method: data ? "POST" : "GET",
    headers: { Authorization: `Bearer ${FAYMAIL_KEY}`, "Content-Type": "application/json" },
    body: JSON.stringify(data),
    signal: AbortSignal.timeout(30_000),
    redirect: "error",
  });
  if (!response.ok) throw new Error(`${path}: HTTP ${response.status}`);
  return response.json();
}

let cursor = "0";
try {
  cursor = (await readFile(state, "utf8")).trim();
} catch (error) {
  if (error.code !== "ENOENT") throw error;
}

for (;;) {
  const page = await call("mail/sync", { last_email_id: cursor, limit: 50 });
  for (const { id } of page.emails) {
    const mail = await call(`mail/${encodeURIComponent(id)}`);
    console.log(`${mail.received_at}  ${mail.from}  ${mail.subject}`);
  }
  // Save only after handling the page. A crash repeats a page instead of losing one.
  cursor = page.next_last_email_id;
  const temp = `${state}.${process.pid}.tmp`;
  await writeFile(temp, cursor, { mode: 0o600, flag: "wx" });
  await rename(temp, state);
  if (!page.has_more) break;
}
