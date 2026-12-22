"""Importing mail from another provider over IMAP, against a fake server with
a Gmail-style layout and against FayMail's own IMAP server."""
import json
import os
import shutil
import signal
import socket
import subprocess as sp
import time
import urllib.error
import urllib.request
from pathlib import Path

import fake_imap
from fake_imap import message
from foundation import BIN, ROOT, call, cli, port, prepare, run
from imap import sql
from inbox import deliver, provision
from storage import mock_s3
from transport import lab, wait_for

# Read now. The shared setup clears FayMail variables.
SHOTS = os.environ.get("FAY_SHOTS")
ALICE = "alice@one.test"
OLD = "alice@source.test"
PASSWORD = "abcd efgh ijkl mnop"
PROCS = {}


def worker():
    PROCS["worker"] = sp.Popen([BIN, "import-worker"])


def raw(key, path, status=200):
    req = urllib.request.Request(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/{path}",
                                 headers={"Authorization": "Bearer " + key})
    try:
        res = urllib.request.urlopen(req, timeout=60)
    except urllib.error.HTTPError as e:
        res = e
    assert res.status == status, (path, res.status)
    return res.read(), res.headers


def until(check, what, timeout=60):
    end = time.time() + timeout
    while time.time() < end:
        value = check()
        if value:
            return value
        time.sleep(0.3)
    raise AssertionError("timed out waiting for " + what)


def source(server_port, user=OLD, password=PASSWORD, **extra):
    return {"preset": "other", "host": "localhost", "port": server_port, "username": user, "password": password, **extra}


def gmail(account):
    """A Gmail-style account: labels are folders, All Mail holds everything."""
    inbox = account.folder("INBOX")
    sent = account.folder("[Gmail]/Sent Mail", ["\\HasNoChildren", "\\Sent"])
    account.folder("[Gmail]", ["\\Noselect", "\\HasChildren"])
    allmail = account.folder("[Gmail]/All Mail", ["\\HasNoChildren", "\\All"])
    starred = account.folder("[Gmail]/Starred", ["\\HasNoChildren", "\\Flagged"])
    spam = account.folder("[Gmail]/Spam", ["\\HasNoChildren", "\\Junk"])
    trash = account.folder("[Gmail]/Trash", ["\\HasNoChildren", "\\Trash"])
    projects = account.folder("Projects/2025", ["\\HasNoChildren"])
    a1 = message("Quarterly plan", "a1@source.test")
    a2 = message("Budget review", "a2@source.test")
    s1 = message("Re: Budget review", "s1@source.test", sender=OLD)
    x1 = message("Archived note", "x1@source.test")
    p1 = message("Project kickoff", "p1@source.test")
    plain = message("No message id here")
    inbox.add(a1, ["\\Seen", "\\Flagged"], "03-Feb-2026 10:00:00 +0000")
    inbox.add(a2)
    inbox.add(plain, ["\\Seen"])
    inbox.add(message("Deleted on the old server", "d1@source.test"), ["\\Deleted"])
    refused = inbox.add(message("Broken on the old server", "b1@source.test"))
    account.refuse_fetch.add(("INBOX", refused))
    inbox.add(message("Huge attachment", "h1@source.test", size=30000))
    sent.add(s1, ["\\Seen"])
    for m in (a1, a2, s1, x1, p1, plain):
        allmail.add(m)
    starred.add(a1, ["\\Flagged"])
    spam.add(message("You won", "spam1@source.test"))
    trash.add(message("Old thing", "t1@source.test"))
    projects.add(p1)
    projects.add(a2)
    return inbox


def subjects(read, folder=None):
    """Every subject in a folder, newest page first."""
    out, before = [], None
    while True:
        query = [f"folder={folder}"] if folder else []
        if before:
            query.append(f"before={before}")
        page = call(read, "GET", "mail" + ("?" + "&".join(query) if query else ""))
        out += [m["subject"] for m in page["emails"]]
        if not page["has_more"]:
            return sorted(out)
        before = page["emails"][-1]["id"]


def folders(read):
    return {f["display_name"]: f for f in call(read, "GET", "mail/folders")["folders"]}


def exercise(fake, plain, starttls, stranger):
    admin, mailbox, read, _ = provision("one.test", ALICE)
    presets = call(admin, "GET", "admin/imports/presets")
    assert presets["enabled"] and presets["per_account"] == 3
    gm = {p["id"]: p for p in presets["presets"]}["gmail"]
    assert gm["host"] == "imap.gmail.com" and gm["help"].startswith("https://support.google.com/")
    assert not {p["id"]: p for p in presets["presets"]}["outlook"]["available"]
    assert call(admin, "GET", "admin")["access"]["imports"] is True
    print("PASS presets, help links and the server switch")

    account = fake_imap.Account(OLD, PASSWORD)
    gmail(account)
    fake.accounts[OLD] = account
    fp = fake.server_address[1]

    # Refusals the person can act on, with the provider's help page.
    bad = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(fp, password="wrong"), 422)
    assert bad["error"] == "import_login_failed" and "app password" in bad["message"], bad
    assert "AUTHENTICATIONFAILED" in bad["detail"]
    off = fake_imap.Account("off@source.test", PASSWORD)
    off.imap_off = True
    fake.accounts["off@source.test"] = off
    res = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(fp, user="off@source.test"), 422)
    assert res["error"] == "import_imap_off" and "IMAP is turned off" in res["message"], res
    res = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check",
               {"preset": "gmail", "username": "x@gmail.test", "password": "y"}, 422)
    # Gmail itself is not reachable from the test, but the preset fixes the server.
    assert res["error"] in ("import_unreachable", "import_login_failed", "import_certificate"), res
    for host, p_ in [("127.0.0.1", 993), ("localhost", 993), ("10.0.0.1", 993), ("169.254.169.254", 993), ("[::1]", 993)]:
        res = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(p_, host=host), 422)
        assert res["error"] == "import_server_refused", (host, res)
    call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(25), 400)
    res = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(plain.server_address[1]), 422)
    assert res["error"] == "import_server_refused" and "encrypted" in res["message"], res
    res = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(stranger.server_address[1]), 422)
    assert res["error"] == "import_certificate", res
    print("PASS refused passwords, IMAP off, private addresses, plain text and unknown certificates")

    starttls.accounts[OLD] = account
    preview = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(starttls.server_address[1]))
    assert len(preview["folders"]) == 7
    preview = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports/check", source(fp))
    order = [(f["name"], f["target_name"], f["selected"], f["skipped"]) for f in preview["folders"]]
    assert order == [
        ("INBOX", "Inbox", True, False),
        ("[Gmail]/Sent Mail", "Sent", True, False),
        ("Projects/2025", "Projects/2025", True, False),
        ("[Gmail]/Spam", "Junk", False, False),
        ("[Gmail]/Trash", "Trash", False, False),
        ("[Gmail]/All Mail", "Archive, for mail in no other folder", True, False),
        ("[Gmail]/Starred", "", False, True),
    ], order
    inbox_row = preview["folders"][0]
    assert inbox_row["messages"] == 6 and inbox_row["bytes"] > 30000
    assert preview["storage"]["free_bytes"] > 0 and preview["storage"]["packs"] is None
    assert "STORE" not in account.commands and "SELECT" not in account.commands
    print("PASS preview maps Gmail labels, skips Starred, leaves Junk and Trash unticked, STARTTLS works")

    started = call(admin, "POST", f"admin/mailboxes/{mailbox}/imports", source(fp), 201)
    imp = started["import_id"]
    assert started["state"] == "copying" and "password" not in json.dumps(started).lower().replace("password_kept", "").replace("password_deleted_by", "")
    call(admin, "POST", f"admin/mailboxes/{mailbox}/imports", source(fp), 409)
    state = until(lambda: (s := call(admin, "GET", f"admin/imports/{imp}"))["state"] == "syncing" and s, "first pass")
    assert subjects(read) == ["Budget review", "No message id here", "Quarterly plan"], subjects(read)
    named = folders(read)
    assert subjects(read, named["Sent"]["id"]) == ["Re: Budget review"]
    assert subjects(read, named["Projects/2025"]["id"]) == ["Project kickoff"]
    assert subjects(read, named["Archive"]["id"]) == ["Archived note"]
    assert subjects(read, named["Junk"]["id"]) == [] and subjects(read, named["Trash"]["id"]) == []
    plan = [m for m in call(read, "GET", "mail")["emails"] if m["subject"] == "Quarterly plan"][0]
    assert plan["seen"] and plan["received_at"].startswith("2026-02-03T10:00:00"), plan
    by = {f["name"]: f for f in state["folders"]}
    assert (by["INBOX"]["imported"], by["INBOX"]["failed"]) == (3, 2), by["INBOX"]
    assert by["Projects/2025"]["present"] == 1 and by["[Gmail]/All Mail"]["imported"] == 1
    assert by["[Gmail]/All Mail"]["present"] == 5
    assert state["failures"] == 2 and state["password_kept"]
    mailbox_id = mailbox
    events = sql(f"SELECT count(*) FROM mail_events WHERE mailbox_id='{mailbox_id}'")
    assert events == "0", events
    for cmd in ("STORE", "APPEND", "COPY", "MOVE", "EXPUNGE", "DELETE", "SELECT", "CREATE", "RENAME"):
        assert cmd not in account.commands, cmd
    print("PASS first copy: folders, labels once, dates, flags, no webhook events, nothing written to the old server")

    failures = call(admin, "GET", f"admin/imports/{imp}/failures")["failures"]
    kinds = {f["subject"]: f for f in failures}
    assert kinds["Broken on the old server"]["kind"] == "unreadable"
    broken = kinds["Broken on the old server"]
    assert broken["error"].startswith("The old server refused to hand over this message"), broken
    assert "could not be FETCHed" in broken["detail"] and "FETCHed" not in broken["error"], broken
    assert kinds["Huge attachment"]["detail"] is None
    assert kinds["Huge attachment"]["kind"] == "too_large" and kinds["Huge attachment"]["folder"] == "INBOX"
    body, headers = raw(admin, f"admin/imports/{imp}/failures/{kinds['Huge attachment']['failure_id']}/message")
    assert headers["X-FayMail-Partial"] == "no" and len(body) >= 30000 and b"Huge attachment" in body
    body, headers = raw(admin, f"admin/imports/{imp}/failures/{kinds['Broken on the old server']['failure_id']}/message")
    assert headers["X-FayMail-Partial"] == "headers" and b"Broken on the old server" in body and b"Hello" not in body
    account.refuse_fetch.clear()
    assert call(admin, "POST", f"admin/imports/{imp}/retry", {})["retrying"] == 1
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["failures"] == 1, "retry")
    assert "Broken on the old server" in subjects(read)
    print("PASS failed messages are listed, downloadable from the old server and retried")

    # New mail at the old provider during the move, and the same message
    # arriving at FayMail directly once MX points here.
    inbox_box = account.folders["INBOX"][1]
    inbox_box.add(message("Arrived during the move", "late@source.test"))
    twin = message("Sent to both", "twin@source.test")
    deliver(twin)
    inbox_box.add(twin)
    until(lambda: "Arrived during the move" in subjects(read), "sync pass")
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["folders"][0]["present"] >= 1, "twin counted")
    assert subjects(read).count("Sent to both") == 1
    # The old server renumbers INBOX: nothing is copied twice.
    renumbered = fake_imap.Mailbox(validity=99)
    for _, flags, date, raw_ in inbox_box.messages:
        renumbered.add(raw_, flags, date)
    account.folders["INBOX"] = ([], renumbered)
    before = subjects(read)
    passes = call(admin, "GET", f"admin/imports/{imp}")["last_pass_at"]
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["last_pass_at"] != passes, "pass after renumbering")
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["last_pass_at"] != passes, "second pass", 30)
    assert subjects(read) == before, (subjects(read), before)
    print("PASS syncing brings new mail, skips mail that also arrived here, survives renumbering")

    # Too many connections, then a refused password three times.
    account.busy = 2
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["reason"] == "provider_limit", "provider limit")
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["state"] == "syncing" and account.busy == 0, "recovery")
    account.password = "a new password"
    paused = until(lambda: (s := call(admin, "GET", f"admin/imports/{imp}"))["reason"] == "login" and s, "login pause", 90)
    assert paused["state"] == "paused" and "did not accept" in paused["error"], paused
    assert "AUTHENTICATIONFAILED" in paused["detail"] and "AUTHENTICATIONFAILED" not in paused["error"], paused
    logins = account.commands.count("LOGIN")
    time.sleep(4)
    assert account.commands.count("LOGIN") == logins, "kept trying a refused password"
    res = call(admin, "PUT", f"admin/imports/{imp}/password", {"password": "still wrong"}, 422)
    assert res["error"] == "import_login_failed"
    call(admin, "PUT", f"admin/imports/{imp}/password", {"password": "a new password"})
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["state"] == "syncing", "resume after new password")
    print("PASS backs off on too many connections, stops after three refused passwords, resumes with a new one")

    # Finish: one last pass, then the password goes. Pressed during a slow
    # pass, it must not wait for that pass's lease to run out.
    inbox_box = account.folders["INBOX"][1]
    inbox_box.add(message("Last one in", "last@source.test"))
    for n in range(4):
        inbox_box.add(message(f"Late {n}", f"late{n}@source.test"))
    fake.delay = 0.5
    until(lambda: sql(f"SELECT lease_id IS NOT NULL FROM imports WHERE import_id='{imp}'") == "t", "a pass in progress")
    call(admin, "POST", f"admin/imports/{imp}/finish")
    done = until(lambda: (s := call(admin, "GET", f"admin/imports/{imp}"))["state"] == "done" and s, "finish", 30)
    fake.delay = 0
    assert not done["password_kept"] and done["secret_deleted_at"]
    assert "Last one in" in subjects(read)
    assert sql(f"SELECT secret IS NULL FROM imports WHERE import_id='{imp}'") == "t"
    assert sql(f"SELECT count(*) FROM audit_events WHERE subject='{imp}' AND action='import.secret_deleted'") == "1"
    call(admin, "POST", f"admin/imports/{imp}/retry", {}, 409)
    raw(admin, f"admin/imports/{imp}/failures/{kinds['Huge attachment']['failure_id']}/message", 409)
    print("PASS Finish makes a last pass and deletes the password")
    return admin


def interrupted(admin):
    """The worker is killed mid-copy and resumes without gaps or copies."""
    bob = "bob@one.test"
    box = call(admin, "POST", "admin/mailboxes", {"address": bob})["mailbox_id"]
    read = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read"})["token"]
    account = fake_imap.Account("bob@source.test", PASSWORD)
    inbox = account.folder("INBOX")
    for n in range(120):
        inbox.add(message(f"Note {n:03}", f"n{n}@source.test" if n % 7 else None, body=f"Number {n}"))
    fake = PROCS["fake"]
    fake.accounts["bob@source.test"] = account
    fake.delay = 0.03
    imp = call(admin, "POST", f"admin/mailboxes/{box}/imports",
               source(fake.server_address[1], user="bob@source.test"), 201)["import_id"]
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["folders"][0]["imported"] >= 10, "some copied")
    PROCS["worker"].send_signal(signal.SIGKILL)
    PROCS["worker"].wait()
    sql(f"UPDATE imports SET lease_expires_at=now() WHERE import_id='{imp}'")
    worker()
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["state"] == "syncing", "resumed copy", 120)
    fake.delay = 0
    got = subjects(read)
    assert got == [f"Note {n:03}" for n in range(120)], (len(got), got[:5])
    call(admin, "DELETE", f"admin/imports/{imp}")
    assert sql(f"SELECT secret IS NULL FROM imports WHERE import_id='{imp}'") == "t"
    print("PASS a killed worker resumes with no gaps or copies; cancelling deletes the password")


def quota(admin):
    """A full mailbox pauses the import until there is room."""
    carol = "carol@one.test"
    box = call(admin, "POST", "admin/mailboxes", {"address": carol})["mailbox_id"]
    call(admin, "PUT", f"admin/mailboxes/{box}", {"active": True, "quota_bytes": 1000})
    account = fake_imap.Account("carol@source.test", PASSWORD)
    inbox = account.folder("INBOX")
    for n in range(5):
        inbox.add(message(f"Bulky {n}", f"bulky{n}@source.test", size=600))
    fake = PROCS["fake"]
    fake.accounts["carol@source.test"] = account
    imp = call(admin, "POST", f"admin/mailboxes/{box}/imports",
               source(fake.server_address[1], user="carol@source.test"), 201)["import_id"]
    paused = until(lambda: (s := call(admin, "GET", f"admin/imports/{imp}"))["reason"] == "quota" and s, "quota pause")
    assert paused["folders"][0]["imported"] == 1
    call(admin, "PUT", f"admin/mailboxes/{box}", {"active": True, "quota_bytes": 100000})
    call(admin, "POST", f"admin/imports/{imp}/resume")
    done = until(lambda: (s := call(admin, "GET", f"admin/imports/{imp}"))["state"] == "syncing" and s, "resume after room")
    assert done["folders"][0]["imported"] == 5
    print("PASS a full mailbox pauses the import, and it carries on when there is room")


def from_faymail(admin):
    """Importing from a real IMAP server: FayMail's own."""
    two, box2, read2, _ = provision("two.test", "dan@two.test")
    call(two, "PUT", f"admin/mailboxes/{box2}", {"active": True, "imap": True})
    imap_key = call(two, "POST", "admin/keys", {"mailbox_id": box2, "scope": "mail:imap"})["token"]
    deliver(message("From the real server", "real1@two.test").replace(b"alice@source.test", b"dan@two.test"), to="dan@two.test")
    made = call(read2, "POST", "mail/folders", {"name": "Clients/Acme"})
    deliver(message("Acme contract", "acme1@two.test").replace(b"alice@source.test", b"dan@two.test"), to="dan@two.test")
    acme = [m for m in call(read2, "GET", "mail")["emails"] if m["subject"] == "Acme contract"][0]
    call(read2, "POST", f"mail/{acme['id']}/move", {"folder": made["id"]})
    erin = "erin@one.test"
    box = call(admin, "POST", "admin/mailboxes", {"address": erin})["mailbox_id"]
    read = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read"})["token"]
    tls_port = int(os.environ["TLS_PORT"])
    preview = call(admin, "POST", f"admin/mailboxes/{box}/imports/check", source(tls_port, user="dan@two.test", password=imap_key))
    names = [f["name"] for f in preview["folders"]]
    assert "Clients/Acme" in names and "Sent" in names, names
    imp = call(admin, "POST", f"admin/mailboxes/{box}/imports",
               source(tls_port, user="dan@two.test", password=imap_key), 201)["import_id"]
    until(lambda: call(admin, "GET", f"admin/imports/{imp}")["state"] == "syncing", "copy from FayMail")
    assert subjects(read) == ["From the real server"]
    assert subjects(read, folders(read)["Clients/Acme"]["id"]) == ["Acme contract"]
    call(admin, "POST", f"admin/imports/{imp}/finish")
    print("PASS imports from a real IMAP server (FayMail's own), with nested folders")


def certificates():
    """A test authority with a server certificate under it, and a stranger's
    self-signed certificate that FayMail must refuse."""
    ec = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    def openssl(*a):
        sp.run(["openssl", *a], check=True, capture_output=True)
    openssl("req", "-x509", *ec, "-keyout", "ca-key.pem", "-out", "ca.pem", "-days", "1", "-subj", "/CN=Test CA")
    openssl("req", *ec, "-keyout", "key.pem", "-out", "leaf.csr", "-subj", "/CN=localhost")
    Path("leaf.ext").write_text("basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:localhost\n"
                                "keyUsage=digitalSignature\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca-key.pem", "-CAcreateserial",
            "-out", "cert.pem", "-days", "1", "-extfile", "leaf.ext")
    openssl("req", "-x509", *ec, "-keyout", "other-key.pem", "-out", "other-cert.pem", "-days", "1",
            "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
            "-addext", "basicConstraints=critical,CA:FALSE")


def browser(admin):
    """The dashboard flow in Chromium. FAY_SHOTS keeps a screenshot of each step."""
    import re
    from playwright.sync_api import expect, sync_playwright
    from dashboard import Pages
    shots = SHOTS
    box = call(admin, "POST", "admin/mailboxes", {"address": "frank@one.test"})["mailbox_id"]
    account = fake_imap.Account("frank@source.test", PASSWORD)
    gmail(account)
    fake = PROCS["fake"]
    fake.accounts["frank@source.test"] = account
    tenant = call(admin, "GET", "me")["tenant_id"]
    printed = sp.check_output([BIN, "invite", "owner@one.test", "--tenant", tenant, "--print"], text=True)
    token = re.search(r"#/password/(fl_[0-9a-f]{64})", printed).group(1)
    base = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/"
    with sync_playwright() as p:
        chrome = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
        page = chrome.new_page()
        page.set_default_timeout(15000)
        view = Pages(page, shots)
        try:
            page.goto(base + "#/password/" + token)
            page.get_by_label("New password").fill("purple otter umbrella")
            page.get_by_label("Repeat it").fill("purple otter umbrella")
            page.get_by_role("button", name="Save and sign in").click()
            expect(page.get_by_role("heading", name="one.test", level=1)).to_be_visible()
            expect(page.locator("[aria-busy]")).to_have_count(0)
            mailbox_page = f"#/admin/{tenant}/mailboxes/{box}"
            view.go(mailbox_page)
            expect(page.get_by_role("heading", name="Import mail")).to_be_visible()
            page.get_by_role("heading", name="Import mail").scroll_into_view_if_needed()
            view.show("import-card")
            page.get_by_role("link", name="Start an import").click()
            expect(page.get_by_text("Gmail needs an app password")).to_be_visible()
            view.show("import-start")
            view.show("import-start", size=(390, 844))
            page.set_viewport_size({"width": 1280, "height": 900})
            page.get_by_label("Provider").select_option("other")
            page.get_by_label("IMAP server").fill("localhost")
            page.get_by_label("Port").fill(str(fake.server_address[1]))
            page.get_by_label("Username").fill("frank@source.test")
            page.get_by_label("App password", exact=True).fill("my normal password")
            page.get_by_role("button", name="Check").click()
            expect(page.get_by_role("alert")).to_contain_text("did not accept the address and app password")
            view.show("import-refused")
            page.get_by_label("App password", exact=True).fill(PASSWORD)
            page.get_by_role("button", name="Check").click()
            expect(page.get_by_role("heading", name="Choose folders")).to_be_visible()
            expect(page.get_by_label("Copy [Gmail]/Spam")).not_to_be_checked()
            view.show("import-preview", size=(1280, 900))
            view.show("import-preview", size=(390, 844))
            page.set_viewport_size({"width": 1280, "height": 900})
            page.get_by_role("button", name="Start import").click()
            expect(page.get_by_text("Keeping in step")).to_be_visible(timeout=60000)
            expect(page.get_by_text("Finish the move", exact=True)).to_be_visible()
            view.show("import-progress", size=(1280, 900))
            view.show("import-progress", size=(390, 844))
            page.set_viewport_size({"width": 1280, "height": 900})
            page.get_by_role("button", name=re.compile("could not be copied")).click()
            expect(page.get_by_role("cell", name="Broken on the old server")).to_be_visible()
            expect(page.get_by_text("refused to hand over this message")).to_be_visible()
            expect(page.get_by_text("could not be FETCHed")).to_be_hidden()
            page.get_by_text("Details", exact=True).first.click()
            expect(page.get_by_text("could not be FETCHed")).to_be_visible()
            view.show("import-failures", size=(1280, 900))
            view.show("import-failures", size=(390, 844))
            page.set_viewport_size({"width": 1280, "height": 900})
            account.password = "rotated password"
            expect(page.get_by_text("refused the app password three times")).to_be_visible(timeout=60000)
            view.show("import-paused", size=(1280, 900))
            page.get_by_label("New app password").fill("rotated password")
            page.get_by_role("button", name="Save and try again").click()
            expect(page.get_by_text("Keeping in step")).to_be_visible(timeout=30000)
            page.get_by_role("button", name="Finish move").click()
            page.get_by_role("dialog").get_by_role("button", name="Finish move").click()
            expect(page.get_by_text("The app password was deleted.")).to_be_visible(timeout=30000)
            view.show("import-done", size=(1280, 900))
            view.go(mailbox_page)
            expect(page.get_by_role("cell", name="frank@source.test")).to_be_visible()
            page.get_by_role("cell", name="frank@source.test").scroll_into_view_if_needed()
            view.show("import-card-done", size=(1280, 900))
            assert view.problems == [], view.problems
            print("PASS the dashboard starts, follows, unblocks and finishes an import")
        except BaseException:
            page.screenshot(path=(shots or ".") + "/import-failure.png")
            print("page problems:", view.problems)
            raise
        finally:
            chrome.close()


def checks():
    shutil.copytree(ROOT / "config", "config")
    for item in ["lab", "compose.yaml"]:
        shutil.copy(ROOT / item, item)
    os.environ["COMPOSE_PROJECT_NAME"] = "fayimport" + str(os.getpid())
    os.environ["FAY_ACCESS"] = "api,imap"
    os.environ["FAY_IMAP_ADDR"] = f"127.0.0.1:{port()}"
    os.environ["TLS_PORT"] = str(port())
    os.environ["FAY_SMTP_ADDR"] = "off"
    os.environ["FAY_SUBMISSION_ADDR"] = "off"
    certificates()
    fake = fake_imap.start(port())
    plain = fake_imap.start(port(), tls_mode="plain")
    starttls = fake_imap.start(port(), tls_mode="starttls")
    stranger = fake_imap.start(port(), cert="other-cert.pem", key="other-key.pem")
    PROCS["fake"] = fake
    listed = [f"localhost:{fake.server_address[1]}", f"localhost:{plain.server_address[1]}/starttls",
              f"localhost:{starttls.server_address[1]}/starttls", f"localhost:{stranger.server_address[1]}",
              f"localhost:{os.environ['TLS_PORT']}"]
    os.environ.update({
        "FAY_IMPORTS": "on", "FAY_TEST_IMPORT_PRIVATE_HOSTS": ",".join(listed), "FAY_TEST_IMPORT_CA": "ca.pem",
        "FAY_IMPORT_SYNC_SECONDS": "1", "FAY_IMPORT_BACKOFF_SECONDS": "1", "FAY_IMPORT_MAX_MESSAGE_BYTES": "20000",
        "FAY_IMPORT_WORKERS": "2", "FAY_IMPORT_CHECKS_PER_HOUR": "200",
    })
    cli("migrate")
    tls_env = dict(os.environ, FAY_IMAP_ADDR=f"127.0.0.1:{os.environ['TLS_PORT']}",
                   FAY_IMAP_TLS_CERT="cert.pem", FAY_IMAP_TLS_KEY="key.pem", FAY_IMAP_HOST="localhost")
    procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"]), sp.Popen([BIN, "imap"], env=tls_env)]
    worker()
    try:
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
        wait_for(lambda: socket.socket().connect_ex(("127.0.0.1", int(os.environ["TLS_PORT"]))) == 0)
        admin = exercise(fake, plain, starttls, stranger)
        interrupted(admin)
        quota(admin)
        from_faymail(admin)
        browser(admin)
    finally:
        lab("down")
        for proc in procs + [PROCS["worker"]]:
            proc.terminate()
            proc.wait()
        for server in (fake, plain, starttls, stranger):
            server.shutdown()


if __name__ == "__main__":
    prepare()
    run(False, checks)
    with mock_s3() as config:
        os.environ.update(config)
        run(True, checks)
