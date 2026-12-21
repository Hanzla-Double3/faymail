// Node 20+. Set FAYMAIL_WEBHOOK_SECRET and put an HTTPS proxy in front of this receiver.
import { createHmac, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";

const secret = process.env.FAYMAIL_WEBHOOK_SECRET;
if (!secret) throw new Error("Set FAYMAIL_WEBHOOK_SECRET");
const seen = new Set(); // Use a database with a unique event_id in a real receiver.

function valid(headers, body) {
  const stamp = headers["faymail-timestamp"] ?? "";
  if (!/^\d+$/.test(stamp) || Math.abs(Date.now() / 1000 - Number(stamp)) > 300) return false;
  const digest = createHmac("sha256", secret).update(stamp + ".").update(body).digest("hex");
  const expected = Buffer.from("v1=" + digest);
  const actual = Buffer.from(headers["faymail-signature"] ?? "");
  return expected.length === actual.length && timingSafeEqual(expected, actual);
}

createServer((req, res) => {
  const reply = status => res.writeHead(status).end();
  if (req.method !== "POST") return reply(405);
  const chunks = [];
  let size = 0;
  req.on("data", chunk => {
    size += chunk.length;
    if (size <= 65536) chunks.push(chunk);
  });
  req.on("end", () => {
    if (size > 65536) return reply(413);
    const body = Buffer.concat(chunks);
    if (!valid(req.headers, body)) return reply(401);
    let event;
    try {
      event = JSON.parse(body.toString("utf8"));
    } catch {
      return reply(400);
    }
    if (!event?.event_id) return reply(400);
    if (!seen.has(event.event_id)) {
      seen.add(event.event_id);
      // send.status requires send_events in the mailbox settings.
      const what = event.type === "mail.received"
        ? `New mail ${event.email_id}`
        : `Update on send ${event.send_id}`;
      console.log(`${what} in mailbox ${event.mailbox_id}`);
    }
    reply(204);
  });
}).listen(Number(process.env.PORT ?? 9000), "127.0.0.1");
