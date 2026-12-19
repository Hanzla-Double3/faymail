"""Take the README screenshots from synthetic data: python3 tests/screenshots.py"""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import urllib.request

from playwright.sync_api import expect, sync_playwright

from dashboard import Pages
from foundation import BIN, ROOT, call, cli, prepare, run
from inbox import deliver
from sending import sql
from transport import wait_for

OUT = ROOT / "docs" / "images"
DOMAIN, SUPPORT = "harborbooks.example", "support@harborbooks.example"
INBOX = [  # Oldest first: minutes ago, sender, subject, text
    (7300, "events@citylibrary.example", "Reading evening in March", "We would love to host you again."),
    (5900, "jonas@fernwood.example", "Wholesale price list", "Could you send the current list?"),
    (4400, "noreply@parcels.example", "Pickup confirmed for Thursday", "Your pickup is booked."),
    (3000, "amara.o@postbox.example", "Gift wrapping for order 2198", "Is it too late to add gift wrapping?"),
    (1500, "lena@papermill.example", "Re: Reprint of the spring catalogue", "The proofs are ready."),
    (320, "theo.b@postbox.example", "Wrong edition received", "I ordered the hardcover."),
    (95, "accounts@northpress.example", "Statement for December", "Please find the statement attached."),
]
ORDER = """From: Mira Castell <mira@postbox.example>
Subject: Question about order 2214
MIME-Version: 1.0
Content-Type: multipart/mixed; boundary=B

--B
Content-Type: text/html; charset=utf-8

<p>Hello Harbor Books,</p>
<p>My order <b>2214</b> arrived today, thank you for packing it so well. One of the three titles is missing:</p>
<ul><li>The Lighthouse Keeper's Atlas (hardcover)</li></ul>
<p>I attached a photo of the packing slip. Could you check whether it ships separately?</p>
<p>Best wishes,<br>Mira</p>
--B
Content-Type: image/jpeg
Content-Disposition: attachment; filename="packing-slip.jpg"
Content-Transfer-Encoding: base64

""" + ("QUJD" * 19 + "\n") * 3000 + "--B--\n"


def fill():
    admin = json.loads(cli("tenant-create", "Harbor Books", "5368709120"))["token"]
    for domain in (DOMAIN, "orders." + DOMAIN):
        claim = call(admin, "POST", "admin/domains", {"domain": domain})
        Path("answer").write_text(json.dumps(claim["value"]) + "\n")
        call(admin, "POST", f"admin/domains/{domain}/verify")
    box = call(admin, "POST", "admin/mailboxes", {"address": SUPPORT, "quota_bytes": 1073741824})["mailbox_id"]
    for other in ("hello@" + DOMAIN, "receipts@orders." + DOMAIN):
        call(admin, "POST", "admin/mailboxes", {"address": other})
    reader = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read", "push_register": True})["token"]
    sender = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send", "expires_in_seconds": 7776000})["token"]
    call(admin, "PUT", "admin/relay", {"provider": "ses", "region": "eu-west-1", "username": "synthetic", "password": "synthetic"})
    for _, who, subject, text in INBOX:
        deliver(f"From: {who}\r\nSubject: {subject}\r\n\r\n{text}\r\n".encode(), SUPPORT)
    deliver(ORDER.replace("\n", "\r\n").encode(), SUPPORT)
    for number, age in enumerate([row[0] for row in INBOX] + [12], 1):
        sql(f"UPDATE mail SET received_at=now()-interval '{age} minutes' WHERE email_id={number}")
    sql("UPDATE mail SET envelope_from=metadata->>'from'")
    outcomes = [("accepted", "delivered", "jonas@fernwood.example", 4300), ("accepted", "delivered", "amara.o@postbox.example", 2900),
                ("accepted", "bounced", "old.address@postbox.example", 1400), ("unknown", None, "theo.b@postbox.example", 300),
                ("accepted", "delivered", "lena@papermill.example", 80)]
    for n, (status, event, to, age) in enumerate(outcomes):
        request = urllib.request.Request(
            f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/send",
            json.dumps({"to": [to], "subject": "Re: your message", "text": "Thank you."}).encode(),
            {"Authorization": "Bearer " + sender, "Content-Type": "application/json", "Idempotency-Key": f"demo-{n}"})
        with urllib.request.urlopen(request, timeout=10) as response:
            job = json.load(response)["id"]
        final = "content=NULL" if status == "accepted" else "error='response_lost',data_at=now()"
        sql(f"UPDATE sends SET status='{status}',attempts=1,{final},created_at=now()-interval '{age} minutes',"
            f"updated_at=now()-interval '{age} minutes' WHERE send_id='{job}'")
        if event:
            sql("INSERT INTO send_events SELECT tenant_id,'ses',send_id::text,recipients[1],send_id,"
                f"'{event}',updated_at FROM sends WHERE send_id='{job}'")
    sql("INSERT INTO suppressions SELECT tenant_id,'old.address@postbox.example','bounced' FROM tenants")
    return admin, box, reader, sender


def shoot():
    dig = Path("dig")
    dig.write_text(dig.read_text().replace("_faymail.two.test.)", f"_faymail.{DOMAIN}.|_faymail.orders.{DOMAIN}.)"))
    cli("migrate")
    procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"])]
    try:
        base = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}"
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists() and not sp.call([BIN, "health"], stderr=sp.DEVNULL))
        admin, box, reader, sender = fill()
        tenant = call(admin, "GET", "me")["tenant_id"]
        OUT.mkdir(parents=True, exist_ok=True)
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
            page = browser.new_context(device_scale_factor=2, locale="en-GB").new_page()
            view = Pages(page, None)
            page.goto(base)
            for key, label in ((admin, "Sign in"), (reader, "Add key"), (sender, "Add key")):
                if key != admin:
                    view.go("#/signin")
                page.get_by_label("API key").fill(key)
                page.get_by_role("button", name=label, exact=True).click()
                expect(page.get_by_label("API key")).to_have_count(0)
            shots = {
                "inbox": (f"#/mail/{box}/inbox/8", (1280, 800), "light"),
                "overview": (f"#/admin/{tenant}/overview", (1280, 800), "light"),
                "mailbox": (f"#/admin/{tenant}/mailboxes/{box}", (1280, 800), "light"),
                "sending": (f"#/admin/{tenant}/sending", (1280, 800), "light"),
                "dark": (f"#/mail/{box}/inbox/8", (1280, 800), "dark"),
                "phone-inbox": (f"#/mail/{box}/inbox", (390, 800), "light"),
                "phone-sent": (f"#/mail/{box}/sent", (390, 800), "dark"),
            }
            for name, (hash, size, scheme) in shots.items():
                page.emulate_media(color_scheme=scheme)
                view.show(name, hash, size)
                expect(page.locator("#toasts > *")).to_have_count(0, timeout=15000)
                page.mouse.move(size[0] - 5, size[1] - 5)
                page.screenshot(path=OUT / f"{name}.png")
            assert view.problems == [], view.problems
            browser.close()
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    prepare()
    run(False, shoot)
