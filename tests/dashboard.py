"""Dashboard sessions over HTTP, then the real pages in headless Chromium.

Set FAY_SHOTS to a directory to keep a screenshot of every page.
"""
from datetime import datetime, timedelta, timezone
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import time
import urllib.error
import urllib.request
from zoneinfo import ZoneInfo

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec
from playwright.sync_api import expect, sync_playwright

from foundation import BIN, call, cli, prepare, run
from inbox import deliver, provision
from notify import b64
from sending import sql
from transport import ALICE, BOB, wait_for

# Read now. The shared setup clears FayMail variables.
SHOTS = os.environ.get("FAY_SHOTS")
HTML = (b"From: Ada <ada@outside.test>\r\nReply-To: billing@outside.test\r\nSubject: Invoice <img src=x onerror=alert(1)>\r\nMIME-Version: 1.0\r\n"
        b"Content-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: multipart/alternative; boundary=C\r\n\r\n"
        b"--C\r\nContent-Type: text/plain\r\n\r\nPlain version of the invoice.\r\n"
        b"--C\r\nContent-Type: text/html\r\n\r\n<h1>Invoice</h1><p onclick='x()'>Formatted <b>version</b></p>"
        b"<img src='https://tracker.invalid/x'><script>document.title='owned'</script>\r\n--C--\r\n"
        b"--B\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=invoice.pdf\r\n\r\nPDF\r\n--B--\r\n")


def http_call(method, path, headers=None, status=200):
    conn = http.client.HTTPConnection("127.0.0.1", int(os.environ["FAY_API_PORT"]), timeout=10)
    conn.request(method, path, headers=headers or {})
    res = conn.getresponse()
    body = res.read()
    assert res.status == status, (path, res.status, status, body[:200])
    return res, body


def sessions(admin, other, reader):
    def start(token):
        res, body = http_call("POST", "/v1/session", {"Authorization": "Bearer " + token})
        cookie, *flags = res.headers["Set-Cookie"].split("; ")
        assert {"HttpOnly", "Secure", "SameSite=Strict", "Path=/v1"} <= set(flags)
        assert token not in cookie and token.encode() not in body
        return cookie, json.loads(body)["key_id"]
    cookie, key = start(admin)
    foreign, stranger = start(other)
    good = {"Cookie": f"{cookie}; {foreign}", "X-FayMail-Key": key}
    http_call("GET", "/v1/admin", good)
    # A cookie alone is what another site could cause a browser to send.
    http_call("GET", "/v1/admin", {"Cookie": cookie}, 401)
    http_call("GET", "/v1/session", {"Cookie": cookie}, 401)
    http_call("POST", "/v1/session", good, 401)
    http_call("GET", "/v1/admin", {"Cookie": cookie, "X-FayMail-Key": stranger}, 401)
    swapped = f"fay_{stranger.replace('-', '')}={cookie.split('=')[1]}"
    http_call("GET", "/v1/admin", {"Cookie": swapped, "X-FayMail-Key": stranger}, 401)
    http_call("GET", "/v1/admin", {"Authorization": "Bearer " + cookie.split("=")[1]}, 401)
    listed = json.loads(http_call("GET", "/v1/session", good)[1])["keys"]
    assert {k["key_id"] for k in listed} == {key, stranger}
    reading, box_key = start(reader)
    both = {"Cookie": reading, "X-FayMail-Key": box_key}
    http_call("GET", "/v1/mail", both)
    http_call("GET", "/v1/admin", both, 403)
    res, _ = http_call("DELETE", "/v1/session", {"Cookie": foreign, "X-FayMail-Key": stranger})
    assert "Max-Age=0" in res.headers["Set-Cookie"]
    http_call("GET", "/v1/admin", {"Cookie": foreign, "X-FayMail-Key": stranger}, 401)
    sql(f"UPDATE sessions SET expires_at=now() WHERE key_id='{key}'")
    http_call("GET", "/v1/admin", good, 401)
    call(admin, "GET", "admin")
    res, _ = http_call("GET", "/")
    assert "script-src 'self'" in res.headers["Content-Security-Policy"] and "unsafe" not in res.headers["Content-Security-Policy"]
    print("PASS session cookies, cross-site requests, key separation, sign-out and expiry")


class Pages:
    def __init__(self, page, shots):
        self.page, self.shots, self.problems = page, shots, []
        page.on("pageerror", lambda e: self.problems.append(str(e)))
        page.on("console", lambda m: self.problems.append(m.text)
                if m.type == "error" and "Failed to load resource" not in m.text else None)

    def go(self, hash):
        # The app handles the event first, so its loading state is already up.
        self.page.evaluate("""hash => location.hash === hash ? null : new Promise(done => {
            addEventListener("hashchange", done, { once: true });
            location.hash = hash;
        }).then(() => null)""", hash)

    def show(self, name, hash=None, size=(1280, 820)):
        page = self.page
        page.set_viewport_size({"width": size[0], "height": size[1]})
        if hash:
            self.go(hash)
        expect(page.locator("[aria-busy]")).to_have_count(0)
        wide = page.evaluate("[document.documentElement, document.querySelector('main')].some(n => n && n.scrollWidth > n.clientWidth)")
        if wide:
            self.problems.append(f"{name} scrolls sideways at {size[0]}px")
        # Absent values must not reach the page as text.
        stray = page.evaluate(r"(document.querySelector('main') ?? document.body).innerText.match(/\bnull|\bundefined\b|\[object Object\]/)?.[0]")
        if stray:
            self.problems.append(f"{name} shows {stray!r}")
        if self.shots:
            page.screenshot(path=f"{self.shots}/{name}-{size[0]}.png")


def add_key(page, token):
    """Pasting a key, while the server still allows it."""
    page.get_by_role("link", name="Add another account").click()
    page.get_by_role("button", name="Use an API key instead").click()
    page.get_by_label("API key").fill(token)
    page.get_by_role("button", name="Add key").click()


def browse(page, view, a, box, reader, sender, base):
    tenant = call(a, "GET", "me")["tenant_id"]
    printed = sp.check_output([BIN, "invite", "admin@one.test", "--tenant", tenant, "--print"], text=True)
    token = re.search(r"#/password/(fl_[0-9a-f]{64})", printed).group(1)
    page.goto(base)
    page.get_by_label("Email").fill("admin@one.test")
    page.get_by_label("Password").fill("not the password at all")
    page.get_by_role("button", name="Sign in", exact=True).click()
    expect(page.get_by_role("alert")).to_contain_text("Wrong email or password")
    view.show("signin")
    view.show("signin", size=(390, 780))
    page.get_by_role("button", name="Sign in with an API key").click()
    page.get_by_label("API key").fill("fm_wrong")
    page.get_by_role("button", name="Sign in", exact=True).last.click()
    expect(page.get_by_role("alert").last).to_contain_text("not valid")
    view.show("signin-key")
    view.show("forgot", "#/forgot")
    view.show("forgot", "#/forgot", size=(390, 780))
    page.set_viewport_size({"width": 1280, "height": 820})
    page.goto(base + "#/password/" + token)
    expect(page.get_by_text("For admin@one.test")).to_be_visible()
    view.show("password")
    view.show("password", size=(390, 780))
    page.set_viewport_size({"width": 1280, "height": 820})
    page.get_by_label("New password").fill("q1w2e3r4t5y6")
    page.get_by_label("Repeat it").fill("q1w2e3r4t5y6")
    page.get_by_role("button", name="Save and sign in").click()
    expect(page.get_by_role("alert")).to_contain_text("too common")
    page.get_by_label("New password").fill("purple otter umbrella")
    page.get_by_role("button", name="Show").first.click()
    expect(page.get_by_label("New password")).to_have_attribute("type", "text")
    page.get_by_role("button", name="Hide").click()
    expect(page.get_by_label("New password")).to_have_attribute("type", "password")
    page.get_by_label("Repeat it").fill("purple otter umbrella!")
    page.get_by_role("button", name="Save and sign in").click()
    expect(page.get_by_role("alert")).to_contain_text("don't match")
    page.get_by_label("Repeat it").fill("purple otter umbrella")
    page.get_by_role("button", name="Save and sign in").click()
    expect(page.get_by_role("heading", level=1)).to_have_text("one.test")
    assert page.evaluate("document.cookie + JSON.stringify(localStorage) + JSON.stringify(sessionStorage)") == "{}{}"
    assert "#/password/" not in page.url
    # Signing out and back in with the new password.
    page.get_by_role("button", name="Sign out").click()
    page.get_by_role("dialog").get_by_role("button", name="Sign out").click()
    page.get_by_label("Email").fill("Admin@One.test")
    page.get_by_label("Password").fill("purple otter umbrella")
    page.get_by_role("button", name="Sign in", exact=True).click()
    expect(page.get_by_role("heading", level=1)).to_have_text("one.test")

    page.get_by_role("link", name="Domains").click()
    page.get_by_label("Domain", exact=True).fill("second.test")
    page.get_by_role("button", name="Add domain").click()
    value = page.locator(".code", has_text="faymail-verification=").text_content()
    Path("answer").write_text('"unrelated"\n')
    page.get_by_role("button", name="Verify").click()
    expect(page.locator("#toasts")).to_contain_text("not visible yet")
    view.show("domains")
    Path("answer").write_text(json.dumps(value) + "\n")
    page.get_by_role("button", name="Verify").click()
    expect(page.get_by_text("Verified", exact=True)).to_have_count(2)

    page.get_by_role("link", name="Mailboxes").click()
    page.get_by_label("Address").fill("team@second.test")
    page.get_by_role("button", name="Create mailbox").click()
    page.get_by_role("link", name="team@second.test").click()
    page.get_by_label("Webhook", exact=False).first.check()
    page.get_by_label("Webhook URL").fill("https://127.0.0.1/")
    page.get_by_role("button", name="Save notifications").click()
    expect(page.get_by_role("alert").first).to_contain_text("public https://")
    page.get_by_label("Webhook URL").fill("https://hooks.example.com/mail")
    page.get_by_role("button", name="Save notifications").click()
    expect(page.locator(".code", has_text="fmwh_")).to_be_visible()
    page.get_by_role("button", name="Create key").click()
    token = page.locator(".code", has_text="fm_").last.text_content()
    view.show("mailbox")
    page.get_by_role("button", name="Open in this dashboard").click()
    expect(page.get_by_text("No mail yet")).to_be_visible()
    call(token, "GET", "mail")
    print("PASS sign-in, domain, mailbox, webhook and key setup in the browser")

    page.get_by_role("link", name="People").click()
    page.get_by_label("Recovery address").fill("team.home@example.test")
    page.get_by_role("button", name="Add mailbox user").click()
    # This server sends no mail, so the admin passes the link on.
    expect(page.locator(".code", has_text="#/password/fl_")).to_have_text(re.compile(r"^http://127\.0\.0\.1:\d+/app#/password/fl_[0-9a-f]{64}$"))
    expect(page.get_by_text("No password yet")).to_be_visible()
    view.show("people-link")
    page.get_by_role("link", name="Your account").click()
    expect(page.get_by_text("Signed in as admin@one.test")).to_be_visible()
    page.get_by_label("Recovery address").fill("admin.home@example.test")
    page.get_by_label("Current password").last.fill("purple otter umbrella")
    page.get_by_role("button", name="Save recovery address").click()
    expect(page.locator("#toasts")).to_contain_text("Recovery address saved")
    # Codes go by email, which this server cannot send.
    expect(page.get_by_text("two-step sign-in is not available")).to_be_visible()
    print("PASS people and account settings in the browser")

    for credential in (reader, sender):
        add_key(page, credential)
        expect(page).to_have_url(re.compile("#/mail/"))
    view.show("inbox-list", f"#/mail/{box}/inbox")
    page.get_by_role("link", name=re.compile("Invoice")).click()
    expect(page.get_by_text("Plain version")).to_be_visible()
    view.show("message")
    page.get_by_role("button", name="Show formatting").click()
    expect(page.locator(".mail b")).to_have_text("version")
    assert page.locator(".mail img, .mail script, .mail [onclick]").count() == 0
    with page.expect_download() as download:
        page.get_by_role("button", name="Download", exact=True).click()
    assert download.value.suggested_filename == "invoice.pdf" and Path(download.value.path()).read_bytes() == b"PDF"
    deliver(b"From: new@outside.test\r\nSubject: Just arrived\r\n\r\nhi\r\n")
    page.get_by_role("button", name="Refresh").click()
    expect(page.locator(".row").first).to_contain_text("Just arrived")

    # Folders sit in the sidebar under their mailbox, and the open one is marked.
    archive = sql(f"SELECT folder_id FROM folders WHERE mailbox_id='{box}' AND special='archive'")
    trash = sql(f"SELECT folder_id FROM folders WHERE mailbox_id='{box}' AND special='trash'")
    sql(f"UPDATE mail SET folder_id='{archive}' WHERE mailbox_id='{box}' AND metadata->>'subject'='Just arrived'")
    nav = page.get_by_role("navigation", name="Main")
    folder_link = lambda fid: nav.locator(f'a[href="#/mail/{box}/inbox/in/{fid}"]')
    inbox_link = nav.locator(f'a[href="#/mail/{box}/inbox"]')
    expect(inbox_link).to_have_attribute("aria-current", "page")
    folder_link(archive).click()
    messages = page.get_by_role("region", name="Messages")
    # The open message's own HTML can hold headings too.
    expect(messages.get_by_role("heading", level=1)).to_have_text("Archive")
    expect(folder_link(archive)).to_have_attribute("aria-current", "page")
    expect(inbox_link).not_to_have_attribute("aria-current", "page")
    expect(page.locator(".row")).to_have_count(1)
    expect(page.locator(".row").first.get_by_text("Unread")).to_have_count(1)
    page.locator(".row").first.click()
    expect(page.get_by_role("heading", level=2, name="Just arrived")).to_be_visible()
    assert "/inbox/in/" in page.url, page.url
    expect(page.locator(".row").first.get_by_text("Unread")).to_have_count(0)
    wait_for(lambda: sql(f"SELECT flags&1 FROM mail WHERE mailbox_id='{box}' AND metadata->>'subject'='Just arrived'") == "1")
    view.show("folder")
    page.get_by_role("button", name="Mark unread").click()
    expect(page.locator(".row").first.get_by_text("Unread")).to_have_count(1)
    page.locator(".row").first.click()
    page.get_by_role("combobox", name="Move to").select_option(label="Inbox")
    expect(messages.get_by_text("Nothing in Archive")).to_be_visible()
    inbox_link.click()
    page.locator(".row", has_text="Just arrived").click()
    expect(page.get_by_role("button", name="Archive", exact=True)).to_be_visible()
    page.get_by_role("button", name="Delete", exact=True).click()
    expect(page.locator(".row", has_text="Just arrived")).to_have_count(0)
    folder_link(trash).click()
    page.locator(".row", has_text="Just arrived").click()
    view.show("trash-message")
    page.get_by_role("button", name="Delete forever").click()
    page.get_by_role("dialog").get_by_role("button", name="Delete").click()
    expect(messages.get_by_text("Nothing in Trash")).to_be_visible()
    assert sql(f"SELECT count(*) FROM mail WHERE mailbox_id='{box}' AND state='ready' AND metadata->>'subject'='Just arrived'") == "0"
    # People make, rename and delete their own folders.
    nav.get_by_role("button", name="New folder").first.click()
    page.get_by_role("dialog").get_by_label("Name").fill("Reçus/2026")
    page.get_by_role("dialog").get_by_role("button", name="Create folder").click()
    expect(messages.get_by_role("heading", level=1)).to_have_text("Reçus/2026")
    expect(nav.get_by_role("link", name="2026")).to_have_attribute("aria-current", "page")
    view.show("folder-new")
    page.get_by_role("button", name="Rename").click()
    page.get_by_role("dialog").get_by_label("Name").fill("Receipts/2026")
    page.get_by_role("dialog").get_by_role("button", name="Rename").click()
    expect(messages.get_by_role("heading", level=1)).to_have_text("Receipts/2026")
    assert sql(f"SELECT string_agg(name,',' ORDER BY name) FROM folders WHERE mailbox_id='{box}' AND special IS NULL") == "Re&AOc-us,Receipts,Receipts/2026"
    page.get_by_role("button", name="Delete", exact=True).click()
    page.get_by_role("dialog").get_by_role("button", name="Delete folder").click()
    expect(messages.get_by_role("heading", level=1)).to_have_text("Inbox")
    expect(nav.get_by_role("link", name="2026")).to_have_count(0)
    page.set_viewport_size({"width": 390, "height": 780})
    page.get_by_role("button", name="Open menu").click()
    drawer = page.get_by_role("dialog", name="Menu")
    drawer.locator(f'a[href="#/mail/{box}/inbox/in/{trash}"]').click()
    expect(messages.get_by_role("heading", level=1)).to_have_text("Trash")
    page.get_by_role("button", name="Open menu").click()
    expect(page.get_by_role("dialog", name="Menu").locator(f'a[href="#/mail/{box}/inbox/in/{trash}"]')).to_have_attribute("aria-current", "page")
    view.show("drawer-folders", size=(390, 780))
    page.keyboard.press("Escape")
    page.set_viewport_size({"width": 1280, "height": 820})
    # Each mailbox folds away, and stays folded after a reload.
    team = nav.get_by_role("button", name="team@second.test")
    team.click()
    expect(team).to_have_attribute("aria-expanded", "false")
    page.reload()
    expect(nav.get_by_role("button", name="team@second.test")).to_have_attribute("aria-expanded", "false")
    expect(nav.get_by_role("button", name="alice@one.test")).to_have_attribute("aria-expanded", "true")
    view.show("folded")
    nav.get_by_role("button", name="team@second.test").click()
    view.go(f"#/admin/{tenant}/mailboxes/{box}")
    page.get_by_role("button", name="Keep copies in Sent").click()
    expect(page.get_by_role("button", name="Stop keeping copies")).to_be_visible()
    assert sql(f"SELECT keep_sent FROM mailboxes WHERE mailbox_id='{box}'") == "t"
    page.get_by_role("heading", name="Sent folder").scroll_into_view_if_needed()
    view.show("mailbox-sent")
    page.get_by_role("button", name="Stop keeping copies").click()
    expect(page.get_by_role("button", name="Keep copies in Sent")).to_be_visible()
    page.get_by_role("heading", name="Open tracking").scroll_into_view_if_needed()
    view.show("mailbox-opens-off")
    page.get_by_role("button", name="Turn on open tracking").click()
    expect(page.get_by_role("button", name="Turn off open tracking")).to_be_visible()
    assert sql(f"SELECT track_opens FROM mailboxes WHERE mailbox_id='{box}'") == "t"
    page.get_by_role("heading", name="Open tracking").scroll_into_view_if_needed()
    view.show("mailbox-opens-on")
    page.set_viewport_size({"width": 390, "height": 780})
    page.get_by_role("heading", name="Open tracking").evaluate("e => e.scrollIntoView()")
    view.show("mailbox-opens-on", size=(390, 780))
    page.set_viewport_size({"width": 1280, "height": 820})
    page.get_by_role("button", name="Turn off open tracking").click()
    expect(page.get_by_role("button", name="Turn on open tracking")).to_be_visible()
    view.go(f"#/admin/{tenant}/activity")
    # The toast says the same words, so look in the table.
    expect(page.get_by_role("cell", name="Open tracking turned off")).to_be_visible()
    view.go(f"#/mail/{box}/inbox")
    page.get_by_role("link", name=re.compile("Invoice")).click()
    expect(page.get_by_text("Plain version")).to_be_visible()

    page.get_by_role("link", name="Reply").click()
    expect(page.get_by_label("To", exact=True)).to_have_value("billing@outside.test")
    page.get_by_role("button", name="Cc", exact=True).click()
    expect(page.get_by_label("Cc", exact=True)).to_be_focused()
    page.get_by_label("Cc", exact=True).fill("ada@outside.test, lee@outside.test")
    page.get_by_role("button", name="Reply-To").click()
    page.get_by_label("Reply-To").fill("desk@one.test")
    picker = page.locator("input[type=file]")
    picker.set_input_files([{"name": "notes.txt", "mimeType": "text/plain", "buffer": b"line\n"},
                            {"name": "old.eml", "mimeType": "message/rfc822", "buffer": b"Subject: x\n\nx"}])
    picker.set_input_files({"name": "wrong.txt", "mimeType": "text/plain", "buffer": b"wrong"})
    page.get_by_role("button", name="Remove wrong.txt").click()
    picker.set_input_files({"name": "huge.bin", "mimeType": "", "buffer": bytes(10 * 1024 * 1024)})
    expect(page.get_by_role("alert")).to_contain_text("10 MB")
    expect(page.locator("form li")).to_have_count(2)
    # Leaving the page keeps the draft, including its files.
    page.get_by_role("link", name="Send log", exact=True).click()
    page.go_back()
    expect(page.locator("form li")).to_have_count(2)
    expect(page.get_by_label("Reply-To")).to_have_value("desk@one.test")
    view.show("compose")

    def lose(route):
        route.fetch()
        route.abort()
    page.route("**/v1/send", lose, times=1)
    page.get_by_role("button", name="Send", exact=True).click()
    expect(page.get_by_role("alert")).to_contain_text("did not respond")
    page.get_by_role("button", name="Send", exact=True).click()
    expect(page.get_by_role("heading", level=1)).to_have_text("Sent message")
    assert sql("SELECT count(*) FROM sends") == "1"
    expect(page.locator("tr", has_text="lee@outside.test").locator(".badge", has_text="Cc")).to_have_count(1)
    expect(page.get_by_text("Replies go to desk@one.test")).to_be_visible()
    expect(page.get_by_text("old.eml")).to_be_visible()
    assert sql("SELECT encode(attachments[1],'escape')||'|'||(content->'attachments'->1->>'content_type') FROM sends") == \
        "line\n|application/octet-stream"
    view.show("sent-files")
    # A plain message has no Reply-To or files. Nothing absent shows as text.
    page.get_by_role("link", name="Compose", exact=True).click()
    page.get_by_label("To", exact=True).fill("plain@outside.test")
    page.get_by_label("Subject").fill("Plain")
    page.get_by_label("Message", exact=True).fill("Just text.")
    page.get_by_role("button", name="Send", exact=True).click()
    expect(page.get_by_role("heading", level=1)).to_have_text("Sent message")
    view.show("sent-plain")
    # Later steps expect the one message from above.
    sql("DELETE FROM sends WHERE recipients=ARRAY['plain@outside.test']")
    print("PASS inert mail, attachments, live refresh, reply and one message after a lost response")


# Headless Chromium has no push service. Replace only that network step.
BROWSER_PUSH = """(keys) => {
    let device = null;
    const make = (options) => ({
        options, unsubscribe: async () => { device = null; },
        toJSON: () => ({ endpoint: "https://push.example.com/device", expirationTime: null, keys }),
    });
    PushManager.prototype.getSubscription = async () => device;
    PushManager.prototype.subscribe = async (o) => device = make({ applicationServerKey: o.applicationServerKey.buffer });
}"""


def aliases_ui(page, view, tenant, a):
    """Other addresses on a mailbox, and a domain's catch-all."""
    page.set_viewport_size({"width": 1280, "height": 820})
    team = next(m for m in call(a, "GET", "admin")["mailboxes"] if m["address"] == "team@second.test")["mailbox_id"]
    view.go(f"#/admin/{tenant}/mailboxes/{team}")
    other = page.locator("section", has=page.get_by_role("heading", name="Other addresses"))
    other.get_by_label("Address").fill("Sales@second.test")
    other.get_by_role("button", name="Add address").click()
    expect(other.get_by_text("sales@second.test", exact=True)).to_be_visible()
    other.get_by_label("Address").fill("team@second.test")
    other.get_by_role("button", name="Add address").click()
    expect(other.get_by_role("alert")).to_contain_text("already uses that address")
    other.get_by_label("Address").fill("help@second.test")
    other.get_by_role("button", name="Add address").click()
    expect(other.get_by_text("help@second.test", exact=True)).to_be_visible()

    view.go(f"#/admin/{tenant}/domains")
    expect(page.locator("[aria-busy]")).to_have_count(0)
    slot = page.locator("[data-catch-all='second.test']")
    expect(slot).to_contain_text("Off.")
    slot.locator("summary").click()
    expect(slot.get_by_text("Most mail to made-up addresses is spam")).to_be_visible()
    assert slot.get_by_label("Deliver to").input_value() == team
    item = slot.locator("xpath=..")
    if view.shots:
        item.screenshot(path=f"{view.shots}/catch-all-off-1280.png")
    slot.get_by_role("button", name="Turn on catch-all").click()
    expect(slot.get_by_role("button", name="Turn off catch-all")).to_be_visible()
    expect(slot).to_contain_text("Mail to any other address at second.test goes to team@second.test.")
    view.show("domains-catch-all")
    if view.shots:
        item.screenshot(path=f"{view.shots}/catch-all-on-1280.png")
        page.set_viewport_size({"width": 390, "height": 780})
        expect(page.locator("[aria-busy]")).to_have_count(0)
        item.screenshot(path=f"{view.shots}/catch-all-on-390.png")
    assert {d["domain"]: d["catch_all"] for d in call(a, "GET", "admin")["domains"]}["second.test"] == team

    view.show("mailbox-aliases", f"#/admin/{tenant}/mailboxes/{team}")
    expect(other.get_by_text("Also gets mail for any unknown address at")).to_be_visible()
    if view.shots:
        other.screenshot(path=f"{view.shots}/aliases-1280.png")
        page.set_viewport_size({"width": 390, "height": 780})
        expect(page.locator("[aria-busy]")).to_have_count(0)
        other.screenshot(path=f"{view.shots}/aliases-390.png")
        page.set_viewport_size({"width": 1280, "height": 820})
    view.show("mailboxes-aliases", f"#/admin/{tenant}/mailboxes")
    row = page.get_by_role("row", name=re.compile("team@second.test"))
    expect(row).to_contain_text("2 other addresses")
    expect(row).to_contain_text("Catch-all")

    view.go(f"#/admin/{tenant}/mailboxes/{team}")
    other.get_by_role("listitem").filter(has_text="help@second.test").get_by_role("button", name="Remove").click()
    page.get_by_role("dialog").get_by_role("button", name="Remove").click()
    expect(other.get_by_text("help@second.test", exact=True)).to_have_count(0)
    view.go(f"#/admin/{tenant}/domains")
    page.locator("[data-catch-all='second.test']").get_by_role("button", name="Turn off catch-all").click()
    expect(page.locator("[data-catch-all='second.test']")).to_contain_text("Off.")
    view.go(f"#/admin/{tenant}/activity")
    for name in ["Address added", "Address removed", "Catch-all turned on", "Catch-all turned off"]:
        expect(page.get_by_role("cell", name=name, exact=True).first).to_be_visible()
    assert [x["address"] for x in call(a, "GET", "admin")["aliases"]] == ["sales@second.test"]
    print("PASS aliases and catch-all in the browser, with the spam warning before turning it on")


def scheduled_ui(page, view, tenant, a, box, sender):
    """A scheduled send in the send log and on the admin's page, and cancelling from both."""
    def later(key, token=sender):
        when = (datetime.now(timezone.utc) + timedelta(days=3)).isoformat()
        req = urllib.request.Request(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/send", method="POST", data=json.dumps(
            {"to": ["mira@outside.test"], "subject": f"Reminder {key}", "text": "Hi", "send_at": when}).encode(),
            headers={"Authorization": "Bearer " + token, "Content-Type": "application/json", "Idempotency-Key": key})
        return json.load(urllib.request.urlopen(req, timeout=10))["id"]

    def cancel():
        page.get_by_role("button", name="Cancel message").click()
        page.get_by_role("dialog").get_by_role("button", name="Cancel message").click()
        expect(page.locator("#toasts")).to_contain_text("Message cancelled")
        expect(page.get_by_role("button", name="Cancel message")).to_have_count(0)

    page.set_viewport_size({"width": 1280, "height": 820})
    one, two = later("one"), later("two")
    view.show("scheduled-log", f"#/mail/{box}/sent")
    expect(page.get_by_role("row", name=re.compile("Reminder one"))).to_contain_text("Scheduled")
    view.show("scheduled-send", f"#/mail/{box}/sent/{one}")
    expect(page.get_by_text("This message will be sent")).to_be_visible()
    view.show("scheduled-send", size=(390, 780))
    page.set_viewport_size({"width": 1280, "height": 820})
    cancel()
    expect(page.get_by_text("cancelled before it was sent")).to_be_visible()
    expect(page.get_by_role("row", name=re.compile("mira@outside.test"))).to_contain_text("Not sent")
    view.show("scheduled-cancelled")
    view.show("scheduled-list", f"#/admin/{tenant}/sending")
    expect(page.get_by_role("row", name=re.compile("Reminder two"))).to_contain_text("Scheduled")
    view.show("scheduled-admin", f"#/admin/{tenant}/sending/{two}")
    view.show("scheduled-admin", size=(390, 780))
    page.set_viewport_size({"width": 1280, "height": 820})
    cancel()
    expect(page.get_by_role("row", name=re.compile("mira@outside.test"))).to_contain_text("Not sent")
    assert sql(f"SELECT string_agg(DISTINCT status,',') FROM sends WHERE send_id IN ('{one}','{two}')") == "cancelled"
    view.go(f"#/admin/{tenant}/activity")
    expect(page.get_by_role("cell", name="Message cancelled", exact=True)).to_be_visible()

    # Compose schedules in the browser's time zone and says which one.
    view.go(f"#/mail/{box}/compose")
    page.get_by_label("To", exact=True).fill("mira@outside.test")
    page.get_by_label("Subject").fill("Reminder five")
    page.get_by_label("Message").fill("Hi")
    view.show("later-off")
    page.get_by_role("button", name="Send later").click()
    expect(page.get_by_text("In your time zone, Asia/Karachi")).to_be_visible()
    expect(page.get_by_text(re.compile("9:00.*GMT\\+5"))).to_be_visible()
    page.get_by_role("button", name="Don't schedule").click()
    expect(page.get_by_role("button", name="Send", exact=True)).to_be_visible()
    page.get_by_role("button", name="Send later").click()
    day = (datetime.now(ZoneInfo("Asia/Karachi")) + timedelta(days=4)).date().isoformat()
    page.get_by_label("Send at").fill(f"{day}T14:30")
    expect(page.get_by_text(re.compile("2:30.*GMT\\+5"))).to_be_visible()
    # The draft keeps the time while the person looks elsewhere.
    view.go(f"#/mail/{box}/sent")
    view.go(f"#/mail/{box}/compose")
    expect(page.get_by_label("Send at")).to_have_value(f"{day}T14:30")
    for size in ((1280, 820), (390, 780)):
        page.set_viewport_size({"width": size[0], "height": size[1]})
        page.get_by_role("button", name="Schedule", exact=True).evaluate("e => e.scrollIntoView({ block: 'end' })")
        view.show("later-on", size=size)
    page.set_viewport_size({"width": 1280, "height": 820})
    page.get_by_role("button", name="Schedule", exact=True).click()
    expect(page.get_by_text("This message will be sent")).to_be_visible()
    five = page.url.split("/")[-1]
    assert sql(f"SELECT to_char(send_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') FROM sends WHERE send_id='{five}'") == f"{day} 09:30"
    cancel()

    # Revoking a key offers to cancel what it scheduled, ticked at first.
    leaked = call(a, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})
    three, four = later("three", leaked["token"]), later("four", leaked["token"])
    view.go(f"#/admin/{tenant}/keys")
    page.get_by_role("row", name=re.compile(leaked["token"].split("_")[2][:10])).get_by_role("button", name="Revoke").click()
    ask = page.get_by_role("dialog")
    expect(ask.get_by_label("Also cancel 2 scheduled messages")).to_be_checked()
    # The button stays busy while it asks, so view.show would wait for it.
    for width, height in ((390, 780), (1280, 820)):
        page.set_viewport_size({"width": width, "height": height})
        assert not page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth")
        if view.shots:
            page.screenshot(path=f"{view.shots}/scheduled-revoke-{width}.png")
    ask.get_by_role("button", name="Revoke key").click()
    expect(page.locator("#toasts")).to_contain_text("2 scheduled messages cancelled")
    assert sql(f"SELECT string_agg(DISTINCT status,',') FROM sends WHERE send_id IN ('{three}','{four}')") == "cancelled"
    # The checks after this expect the one send they made.
    sql(f"DELETE FROM sends WHERE send_id IN ('{one}','{two}','{three}','{four}','{five}')")
    print("PASS scheduled sends in Compose with the time zone, in the send log and the admin's list, cancelled from both")


def push(page, view, a, box, base):
    page.context.grant_permissions(["notifications"], origin=base.rstrip("/"))
    token = call(a, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read", "push_register": True})["token"]
    add_key(page, token)
    expect(page.get_by_role("heading", name="Inbox")).to_be_visible()
    point = ec.generate_private_key(ec.SECP256R1()).public_key().public_bytes(
        serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
    page.evaluate(BROWSER_PUSH, {"p256dh": b64(point), "auth": b64(bytes(16))})
    page.get_by_role("button", name="Notify this device").click()
    expect(page.locator("#toasts")).to_contain_text("An admin still has to switch")
    assert [d["service"] for d in call(a, "GET", "admin")["subscriptions"]] == ["push.example.com"]

    cdp, found = page.context.new_cdp_session(page), []
    cdp.on("ServiceWorker.workerRegistrationUpdated", lambda e: found.extend(e["registrations"]))
    cdp.send("ServiceWorker.enable")
    # The list can also name a replaced worker, which receives nothing.
    live = lambda: [r for r in found if not r.get("isDeleted")]
    wait_for(lambda: page.evaluate("1") and live())
    deliver(b"From: pushed@outside.test\r\nSubject: Pushed here\r\n\r\nhi\r\n")
    notices = """async () => (await (await navigator.serviceWorker.ready).getNotifications())
        .map((n) => [n.title, n.body, n.data.email_id])"""

    def pushed():
        # A later notice for the same mailbox replaces the earlier one, so pushing again is safe.
        cdp.send("ServiceWorker.deliverPushMessage", {
            "origin": base.rstrip("/"), "registrationId": live()[-1]["registrationId"],
            "data": json.dumps({"type": "mail.received", "mailbox_id": box, "email_id": "4"})})
        time.sleep(1)
        return page.evaluate(notices)
    wait_for(pushed, 40)
    expect(page.locator(".row").first).to_contain_text("Pushed here")
    shown = page.evaluate(notices)
    assert shown == [["New mail", "Open FayMail to read it.", "4"]], shown
    page.get_by_role("button", name="Stop notifying").click()
    expect(page.get_by_role("button", name="Notify this device")).to_be_visible()
    assert call(a, "GET", "admin")["subscriptions"] == []
    print("PASS device registration, service worker notice, live inbox update and removal")


def everything(page, view, tenant, box, send):
    admin = f"#/admin/{tenant}/"
    pages = {"overview": admin + "overview", "domains": admin + "domains", "mailboxes": admin + "mailboxes",
             "mailbox": admin + "mailboxes/" + box, "keys": admin + "keys", "sending": admin + "sending",
             "notifications": admin + "notifications", "activity": admin + "activity", "server": admin + "server", "people": admin + "people", "account": "#/account", "inbox": f"#/mail/{box}/inbox",
             "message": f"#/mail/{box}/inbox/2", "compose": f"#/mail/{box}/compose", "sent": f"#/mail/{box}/sent",
             "job": f"#/mail/{box}/sent/{send}", "add-key": "#/signin", "send-page": admin + "sending/" + send}
    for size in [(1280, 820), (390, 780)]:
        for name, hash in pages.items():
            view.show(name, hash, size)
    page.emulate_media(color_scheme="dark")
    for name in ("overview", "message", "sending"):
        view.show("dark-" + name, pages[name])
    page.emulate_media(color_scheme="light")
    print("PASS every page at 1280 and 390 pixels without overflow, script errors or policy violations")


def checks():
    dig = Path("dig")
    dig.write_text(dig.read_text().replace("_faymail.two.test.)", "_faymail.two.test.|_faymail.second.test.)"))
    os.environ["FAY_VAPID_SUBJECT"] = "mailto:ops@faymail.test"
    cli("migrate")
    os.environ["FAY_PUBLIC_URL"] = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}"
    procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"])]
    try:
        def up():
            try:
                call("bad", "GET", "me", status=401)
                return Path(".local/sockets/inbox.sock").exists()
            except urllib.error.URLError:
                return False
        wait_for(up)
        a, box, reader, sender = provision("one.test", ALICE)
        b, *_ = provision("two.test", BOB)
        sessions(a, b, reader)
        call(a, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})
        deliver(b"From: first@outside.test\r\nSubject: Welcome\r\n\r\nHello there.\r\n")
        deliver(HTML)
        tenant = call(a, "GET", "me")["tenant_id"]
        base = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/"
        assert call(a, "GET", "admin")["access"]["public_url"] == base[:-1]
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
            page = browser.new_page(timezone_id="Asia/Karachi")
            page.set_default_timeout(8000)
            view = Pages(page, SHOTS)
            try:
                browse(page, view, a, box, reader, sender, base)
                aliases_ui(page, view, tenant, a)
                push(page, view, a, box, base)
                send = sql("UPDATE sends SET status='unknown',error='response_lost',data_at=now() RETURNING send_id").split()[0]
                sql(f"UPDATE mailboxes SET notify_mode='webhook' WHERE mailbox_id='{box}'")
                sql(f"INSERT INTO webhook_endpoints(tenant_id,mailbox_id,url,encrypted_secret) VALUES('{tenant}','{box}','https://hooks.example.com/','x')")
                for n in range(3):
                    deliver(f"From: robot{n}@outside.test\r\nSubject: Build {n} finished\r\n\r\nok\r\n".encode())
                sql("UPDATE notification_jobs SET status='exhausted',error='destination_unavailable',http_status=503,attempts=9 "
                    f"WHERE email_id=(SELECT email_id FROM mail WHERE mailbox_id='{box}' AND metadata->>'subject'='Build 0 finished')")
                call(a, "POST", "admin/suppressions", {"address": "bounced@outside.test"})
                # A tracked send, opened twice, and one recipient's delivery report.
                sql(f"UPDATE sends SET open_image='{base}o/x.gif',opened_at=created_at+interval '3 minutes',"
                    f"last_opened_at=created_at+interval '2 hours',opens=2 WHERE send_id='{send}'")
                scheduled_ui(page, view, tenant, a, box, sender)
                everything(page, view, tenant, box, send)
                assert view.problems == [], view.problems

                page.set_viewport_size({"width": 1280, "height": 820})
                view.go(f"#/admin/{tenant}/sending")
                page.get_by_role("button", name="Send again").click()
                page.get_by_role("dialog").get_by_role("button", name="Send again").click()
                expect(page.get_by_text("Unknown outcomes")).to_have_count(0)
                assert sql("SELECT status FROM sends") == "queued"
                page.get_by_role("link", name="Notifications").click()
                page.get_by_role("button", name="Replay").click()
                expect(page.locator("#toasts")).to_contain_text("Queued again")
                read = [k for k in call(a, "GET", "admin")["keys"] if k["scope"] == "mail:read" and k["mailbox_id"] == box]
                view.go(f"#/mail/{box}/inbox")
                expect(page.get_by_role("heading", name="Inbox")).to_be_visible()
                for key in read:
                    call(a, "DELETE", "admin/keys/" + key["key_id"])
                page.get_by_role("button", name="Refresh").click()
                expect(page.locator("#toasts")).to_contain_text("has ended")
                # The page tries the other read key, finds it revoked too, and moves on.
                expect(page).not_to_have_url(re.compile(box + "/inbox"))
                page.get_by_role("button", name="Sign out").click()
                page.get_by_role("dialog").get_by_role("button", name="Sign out").click()
                expect(page.get_by_role("heading", name="Sign in to FayMail")).to_be_visible()
                assert page.context.cookies() == []
                print("PASS unknown send, replay, revoked key and sign-out in the browser")
                # The unsubscribe page, as a recipient sees it. It needs no session.
                req = urllib.request.Request(base + "v1/send", method="POST", data=json.dumps(
                    {"to": ["news@outside.test"], "subject": "News", "text": "Hi", "unsubscribe": True}).encode(),
                    headers={"Authorization": "Bearer " + sender, "Content-Type": "application/json", "Idempotency-Key": "news-1"})
                job = json.load(urllib.request.urlopen(req, timeout=10))["id"]
                link = sql(f"SELECT unsubscribe FROM sends WHERE send_id='{job}'")
                page.goto(link)
                expect(page.get_by_role("heading", name="Unsubscribe")).to_be_visible()
                view.show("unsubscribe")
                view.show("unsubscribe", size=(390, 780))
                page.get_by_role("button", name="Unsubscribe").click()
                expect(page.get_by_role("heading", name="You are unsubscribed")).to_be_visible()
                view.show("unsubscribed", size=(390, 780))
                assert sql("SELECT reason FROM suppressions WHERE address='news@outside.test'") == "unsubscribed"
                assert view.problems == [], view.problems
                print("PASS the unsubscribe page asks first, works without scripts and blocks the address for bulk mail")
            except BaseException:
                page.screenshot(path=(SHOTS or ".") + "/failure.png")
                print("page problems:", view.problems)
                raise
            finally:
                browser.close()
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait()


def styles():
    """The repository keeps compiled CSS, so check it against its source."""
    web = Path(__file__).resolve().parent.parent / "web"
    if not (web / "node_modules").exists():
        print("SKIP stylesheet check. Run npm ci in web/ to enable it.")
        return
    built = sp.run(["npx", "--no-install", "tailwindcss", "-i", "app.src.css", "--minify"], cwd=web,
                   check=True, capture_output=True, text=True).stdout
    assert built.strip() == (web / "app.css").read_text().strip(), "run npm run build in web/"
    print("PASS compiled stylesheet matches its source")


if __name__ == "__main__":
    styles()
    prepare()
    run(False, checks)
