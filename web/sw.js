// Shows a notice when mail arrives. The event holds identifiers only, so the
// notice has no sender or subject.
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("push", (event) => {
  const mail = event.data?.json() ?? {};
  event.waitUntil((async () => {
    for (const client of await self.clients.matchAll({ type: "window" })) client.postMessage(mail);
    await self.registration.showNotification("New mail", {
      body: "Open FayMail to read it.",
      icon: "/icon.svg",
      tag: mail.mailbox_id,
      renotify: Boolean(mail.mailbox_id),
      data: mail,
    });
  })());
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const { mailbox_id, email_id } = event.notification.data ?? {};
  const open = mailbox_id ? `#/mail/${mailbox_id}/inbox/${email_id}` : "#/";
  event.waitUntil((async () => {
    const [client] = await self.clients.matchAll({ type: "window" });
    if (!client) return self.clients.openWindow("/" + open);
    client.postMessage({ open });
    return client.focus();
  })());
});
