"""IMAP access against disposable environments, with local and S3 storage."""
import imaplib
import json
import smtplib
import os
import re
from pathlib import Path
import shutil
import socket
import ssl
import subprocess as sp
import threading
import time
import urllib.error
import urllib.request

from foundation import BIN, ROOT, call, cli, port, prepare, run
from inbox import deliver, provision, sync
from storage import mock_s3
from transport import lab, wait_for

ALICE = "alice@one.test"
PROCS = []
PLAIN = (b"From: Bob <bob@two.test>\r\nTo: alice@one.test\r\nSubject: Lunch plans\r\n"
         b"Date: Tue, 3 Feb 2026 10:00:00 +0000\r\nMessage-ID: <lunch@two.test>\r\n\r\nNoon at the usual place.\r\n")
MIXED = (b"From: Carol <carol@three.test>\r\nTo: alice@one.test\r\nSubject: =?utf-8?q?Caf=C3=A9_report?=\r\n"
         b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b1\r\n\r\n"
         b"--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee attached.\r\n"
         b"--b1\r\nContent-Type: application/pdf; name=r.pdf\r\nContent-Disposition: attachment; filename=r.pdf\r\n"
         b"Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--b1--\r\n")


def note(n):
    return f"From: dan@four.test\r\nTo: alice@one.test\r\nSubject: Note {n}\r\n\r\nNumber {n}\r\n".encode()


def client(user, password, tls=False):
    host, imap_port = os.environ["FAY_IMAP_ADDR"].rsplit(":", 1)
    if tls:
        ctx = ssl.create_default_context(cafile="cert.pem")
        conn = imaplib.IMAP4_SSL("localhost", int(os.environ["TLS_PORT"]), ssl_context=ctx, timeout=10)
    else:
        conn = imaplib.IMAP4(host, int(imap_port), timeout=10)
    conn.login(user, password)
    return conn


def refused(user, password):
    try:
        client(user, password).logout()
    except imaplib.IMAP4.error as e:
        return str(e)
    raise AssertionError("login was accepted")


def session_status(token):
    req = urllib.request.Request(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/session", method="POST",
                                 headers={"Authorization": "Bearer " + token})
    try:
        return urllib.request.urlopen(req, timeout=10).status
    except urllib.error.HTTPError as e:
        return e.status


def sql(statement):
    """Run a statement as the database owner, in either kind of test database."""
    name = f"fayfoundation{os.getpid()}"
    local = sp.run(["docker", "inspect", name + "-db-1"], capture_output=True).returncode == 0
    login = [name + "-db-1", "psql", "-U", "fay_owner", "-d", "faymail"] if local else [name, "psql", "-U", "postgres"]
    return sp.check_output(["docker", "exec", *login, "-v", "ON_ERROR_STOP=1", "-Atc", statement], text=True).strip()


def submission(kind, user=None, password=None):
    """A mail-app connection: plain on loopback, TLS from the start, or STARTTLS."""
    ctx = ssl.create_default_context(cafile="cert.pem")
    if kind == "tls":
        conn = smtplib.SMTP_SSL("localhost", int(os.environ["SMTP_TLS_PORT"]), context=ctx, timeout=10)
    else:
        conn = smtplib.SMTP("localhost", int(os.environ["SMTP_STARTTLS_PORT" if kind == "starttls" else "SMTP_PLAIN_PORT"]),
                            timeout=10)
        conn.ehlo("app.test")
        if kind == "starttls":
            assert "auth" not in conn.esmtp_features, conn.esmtp_features
            conn.starttls(context=ctx)
    conn.ehlo("app.test")
    if user:
        conn.login(user, password)
    return conn


def smtp_refused(kind, user, password):
    try:
        submission(kind, user, password).quit()
    except smtplib.SMTPAuthenticationError as e:
        return e.smtp_error.decode()
    raise AssertionError("login was accepted")


APP_MAIL = (b"From: Alice <alice@one.test>\r\nTo: bob@two.test\r\nCc: carol@three.test\r\n"
            b"Subject: From my phone\r\nMessage-ID: <phone-1@one.test>\r\nMIME-Version: 1.0\r\n"
            b"Content-Type: multipart/related; boundary=r\r\n\r\n"
            b"--r\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hi</p><img src=\"cid:logo@one\">\r\n"
            b"--r\r\nContent-Type: image/png\r\nContent-ID: <logo@one>\r\nContent-Transfer-Encoding: base64\r\n\r\n"
            b"iVBORw0KGgo=\r\n--r--\r\n")


def notice_arrives(key, count):
    def check():
        conn = client(ALICE, key)
        try:
            n = int(conn.select("INBOX")[1][0])
            if n < count:
                return False
            data = conn.fetch(str(n), "(BODY.PEEK[])")[1][0][1]
            return b"Subject: Not delivered" in data and data
        finally:
            conn.logout()
    found = []
    wait_for(lambda: found.append(check()) or found[-1], 30)
    return found[-1]


def smtp(admin, mailbox, send_key, key):
    """Mail apps send over SMTP submission with the same password they read with."""
    sender = call(admin, "GET", "admin")["access"]["imap"]["smtp"]
    assert sender == {"tls_port": None, "starttls_port": int(os.environ["SMTP_PLAIN_PORT"])}, sender
    # Without a relay the message is refused before anything is queued.
    conn = submission("plain", ALICE, key)
    try:
        conn.sendmail(ALICE, ["bob@two.test"], APP_MAIL)
        raise AssertionError("queued without a relay")
    except smtplib.SMTPDataError as e:
        assert e.smtp_code == 554, e
    conn.quit()
    call(admin, "PUT", "admin/relay", {"provider": "resend", "password": "key-one"})

    for user, password in [(ALICE, send_key), (ALICE, "x"), ("bob@one.test", key)]:
        assert "Wrong address or password" in smtp_refused("tls", user, password)
    reader = call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": "mail:imap", "can_send": False})
    assert reader["can_send"] is False
    assert "only read mail" in smtp_refused("starttls", ALICE, reader["token"])
    client(ALICE, reader["token"]).logout()
    call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": "mail:send", "can_send": True}, 400)
    keys = call(admin, "GET", "admin")["keys"]
    assert sorted(k["can_send"] for k in keys if k["scope"] == "mail:imap") == [False, True], keys
    print("PASS SMTP sign-in needs a mail-app password that may send")

    conn = submission("tls", ALICE, key)
    try:
        conn.sendmail("bob@one.test", ["bob@two.test"], APP_MAIL)
        raise AssertionError("another sender was accepted")
    except smtplib.SMTPSenderRefused as e:
        assert e.smtp_code == 553, e
    reply = conn.sendmail(ALICE, ["bob@two.test", "carol@three.test", "dan@four.test"], APP_MAIL)
    assert reply == {}, reply
    conn.quit()
    rows = sql("SELECT send_id||' '||origin||' '||array_to_string(recipients,',')||' '||array_to_string(bcc,',')"
               "||' '||(content->>'message_id') FROM sends WHERE origin='smtp'").splitlines()
    assert len(rows) == 1, rows
    job, origin, recipients, bcc, message_id = rows[0].split(" ")
    assert (origin, recipients, bcc, message_id) == ("smtp", "bob@two.test,carol@three.test", "dan@four.test",
                                                    "phone-1@one.test"), rows
    status = call(send_key, "GET", f"send/{job}")
    assert [(r["address"], r["type"]) for r in status["recipients"]] == [
        ("bob@two.test", "to"), ("carol@three.test", "cc"), ("dan@four.test", "bcc")], status
    content = json.loads(sql(f"SELECT content FROM sends WHERE send_id='{job}'"))
    assert [a.get("content_id") for a in content["attachments"]] == ["logo@one"], content
    # The same message again, as an app does after a lost reply, is queued once.
    conn = submission("starttls", ALICE, key)
    conn.sendmail(ALICE, ["bob@two.test", "carol@three.test", "dan@four.test"], APP_MAIL)
    try:
        conn.sendmail(ALICE, ["bob@two.test"], APP_MAIL)
        raise AssertionError("a reused Message-ID with other recipients was queued")
    except smtplib.SMTPDataError as e:
        assert e.smtp_code == 554, e
    hidden = APP_MAIL.replace(b"Message-ID: <phone-1@one.test>", b"Message-ID: <phone-2@one.test>")
    try:
        conn.sendmail(ALICE, ["bob@two.test"], hidden)
        raise AssertionError("a Cc missing from the envelope was queued")
    except smtplib.SMTPDataError as e:
        assert e.smtp_code == 554, e
    conn.quit()
    assert sql("SELECT count(*) FROM sends WHERE origin='smtp'") == "1"
    print("PASS SMTP over TLS and STARTTLS queues once, with Cc, Bcc, inline image and the app's Message-ID")

    before = int(client(ALICE, key).select("INBOX")[1][0])
    sql(f"UPDATE sends SET status='failed',error='relay_rejected',content=NULL WHERE send_id='{job}'")
    raw = notice_arrives(key, before + 1)
    for line in (b"bob@two.test: it could not be sent (relay_rejected).", b"dan@four.test: it could not be sent",
                 b"In-Reply-To: <phone-1@one.test>"):
        assert line in raw, raw
    assert sql("SELECT count(*) FROM send_notices") == "0"
    sql("INSERT INTO send_events(tenant_id,provider,event_id,recipient,send_id,kind,occurred_at) "
        f"SELECT tenant_id,'resend','ev-1','carol@three.test',send_id,'bounced',now() FROM sends WHERE send_id='{job}'")
    raw = notice_arrives(key, before + 2)
    assert b"carol@three.test: the receiving server refused it." in raw and b"bob@two.test" not in raw, raw
    print("PASS failed and bounced mail-app messages come back as a notice in the sender's inbox")


def used(admin):
    return call(admin, "GET", "admin")["tenant"]["used_bytes"]


def mailbox_user(admin, mailbox):
    """A person signs in as the mailbox, and the same password opens mail apps."""
    added = call(admin, "POST", "admin/people", {"mailbox_id": mailbox, "recovery_email": "alice.home@example.test"})
    # This server sends no mail, so a brand-new person's link comes back to the admin.
    token = re.search(r"#/password/(fl_[0-9a-f]{64})", added["password_link"]["link"]).group(1)
    call(admin, "POST", "admin/people", {"mailbox_id": mailbox, "recovery_email": "alice.home@example.test"}, 409)
    call("none", "POST", "password", {"token": token, "password": "river stone lantern"})
    [person] = call(admin, "GET", "admin")["members"]
    assert person["email"] == ALICE and person["mailbox_id"] == mailbox and not person["admin"], person
    assert person["recovery_email"] == "alice.home@example.test" and person["password_set"]
    c = client(ALICE, "river stone lantern")
    assert c.select("INBOX")[0] == "OK"
    c.logout()
    submission("plain", ALICE, "river stone lantern").quit()
    assert "AUTHENTICATIONFAILED" in refused(ALICE, "river stone lanterns")
    # The password is ALICE's own, not a way into another mailbox.
    assert "AUTHENTICATIONFAILED" in refused("bob@one.test", "river stone lantern")
    call(admin, "DELETE", f"admin/people/{person['identity_id']}")
    assert "AUTHENTICATIONFAILED" in refused(ALICE, "river stone lantern")
    call(admin, "DELETE", f"admin/people/{person['identity_id']}", status=404)
    # Added again, the person keeps their password and gets no new link.
    again = call(admin, "POST", "admin/people", {"mailbox_id": mailbox})
    assert "password_link" not in again and again["created"] is False
    client(ALICE, "river stone lantern").logout()
    print("PASS a mailbox user's password opens IMAP and SMTP for that mailbox only, until removed")


def memory():
    """Wrong passwords from many addresses at once must not grow the process: each check needs 19 MiB."""
    host, port_ = os.environ["FAY_IMAP_ADDR"].rsplit(":", 1)
    pid = PROCS[2].pid

    def rss():
        return next(int(l.split()[1]) for l in open(f"/proc/{pid}/status") if l.startswith("VmRSS")) // 1024

    def attempt(source):
        with socket.socket() as s:
            s.bind((source, 0))
            s.settimeout(60)
            s.connect((host, int(port_)))
            f = s.makefile("rb")
            f.readline()
            for n in range(2):
                s.sendall(f'a{n} LOGIN "nobody{n}@one.test" "not a mail-app key"\r\n'.encode())
                assert b"AUTHENTICATIONFAILED" in f.readline()

    for wave in range(3):
        threads = [threading.Thread(target=attempt, args=(f"127.0.{wave + 10}.{i + 1}",)) for i in range(16)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
    used = rss()
    assert used < 120, f"IMAP uses {used} MiB after failed logins"
    print(f"PASS 96 wrong passwords from 48 addresses at once leave IMAP at {used} MiB")


def exercise():
    admin, mailbox, read, send = provision("one.test", ALICE)
    for raw in (PLAIN, MIXED, note(1)):
        deliver(raw)
    key = call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": "mail:imap"})["token"]
    assert "AUTHORIZATIONFAILED" in refused(ALICE, key)
    keep = f"SELECT keep_sent FROM mailboxes WHERE mailbox_id='{mailbox}'"
    assert sql(keep) == "f"
    call(admin, "PUT", f"admin/mailboxes/{mailbox}", {"active": True, "imap": True})
    # Mail apps expect a Sent folder with everything sent.
    assert sql(keep) == "t"
    assert call(admin, "GET", "admin")["access"]["imap"]["port"] == int(os.environ["FAY_IMAP_ADDR"].rsplit(":", 1)[1])
    altered = key[:-1] + ("1" if key[-1] == "0" else "0")
    for user, password in [(ALICE, read), ("bob@one.test", key), (ALICE, altered), (ALICE, "x")]:
        assert "AUTHENTICATIONFAILED" in refused(user, password)
    assert session_status(key) == 403
    call(key, "POST", "mail/sync", {"last_email_id": "0"}, 403)
    failures = [l for l in Path("imap.log").read_text().splitlines() if l.startswith("Failed sign-in:")]
    assert failures[-1] == "Failed sign-in: service=imap ip=127.0.0.1 failures=5", failures
    assert ALICE not in Path("imap.log").read_text()
    # The operator's overview counts them. Bursts share one write a second later.
    wait_for(lambda: sql("SELECT n FROM daily_counts WHERE name='signin.imap'") == "5")
    print("PASS IMAP keys are separate, bound to one mailbox and need the switch")
    print("PASS failed sign-ins are logged with the client address and no login name")

    a = client(ALICE.upper(), key)
    assert b"IDLE" in a.capability()[1][0]
    typ, data = a.select("INBOX")
    assert typ == "OK" and data == [b"3"], data
    assert a.response("UIDVALIDITY")[1][0].isdigit()
    assert a.list()[1] == [b'(\\HasNoChildren) "/" "INBOX"', b'(\\HasNoChildren \\Archive) "/" "Archive"',
                           b'(\\HasNoChildren \\Drafts) "/" "Drafts"', b'(\\HasNoChildren \\Junk) "/" "Junk"',
                           b'(\\HasNoChildren \\Sent) "/" "Sent"', b'(\\HasNoChildren \\Trash) "/" "Trash"'], a.list()
    typ, data = a.uid("FETCH", "1:*", "(UID FLAGS RFC822.SIZE INTERNALDATE)")
    assert len(data) == 3 and b"UID 1 " in data[0] and b"FLAGS ()" in data[0], data
    assert f"RFC822.SIZE {len(PLAIN)}".encode() in data[0]
    typ, data = a.fetch("1", "(BODY.PEEK[])")
    assert data[0][1] == PLAIN
    typ, data = a.fetch("2", "(ENVELOPE BODYSTRUCTURE BODY.PEEK[1] BODY.PEEK[HEADER.FIELDS (SUBJECT)])")
    text = b"".join(p if isinstance(p, bytes) else p[0] + p[1] for p in data)
    assert b'"APPLICATION" "PDF"' in text and b'"MIXED"' in text, text
    assert b"See attached." in text, text
    assert b"Subject: =?utf-8?q?Caf=C3=A9_report?=" in text
    assert b'(("Carol" NIL "carol" "three.test"))' in text, text
    assert a.search(None, "UNSEEN")[1] == [b"1 2 3"]
    seen = a.fetch("3", "(BODY[TEXT])")[1]
    assert b"FLAGS (\\Seen)" in b"".join(p if isinstance(p, bytes) else p[0] for p in seen), seen
    assert a.search(None, "UNSEEN")[1] == [b"1 2"], a.search(None, "UNSEEN")
    a.literal = "café".encode()
    assert a.search("UTF-8", "SUBJECT")[1] == [b"2"]
    assert a.uid("SEARCH", "FROM", "carol")[1] == [b"2"]
    assert a.search(None, "BODY", "usual")[1] == [b"1"]
    assert a.search(None, "LARGER", "250", "NOT", "SEEN")[1] == [b"2"]
    print("PASS IMAP select, fetch, structure, envelope, implicit seen and search")

    b = client(ALICE, key)
    b.select("INBOX")
    a.store("1", "+FLAGS", "(\\Flagged)")
    b.noop()
    assert any(b"\\Flagged" in r for r in b.untagged_responses.get("FETCH", [])), b.untagged_responses
    typ, data = b.fetch("1", "(FLAGS)")
    assert b"\\Flagged" in data[0]
    # IDLE: new mail is announced while waiting.
    tag = b._new_tag()
    b.send(tag + b" IDLE\r\n")
    assert b.readline().startswith(b"+")
    deliver(note(2))
    line = b.readline()
    assert line == b"* 4 EXISTS\r\n", line
    b.send(b"DONE\r\n")
    assert b.readline().startswith(tag + b" OK")
    print("PASS IMAP flags shared between sessions and IDLE announces new mail")

    before = used(admin)
    a.store("1", "+FLAGS", "(\\Deleted)")
    typ, data = a.expunge()
    assert data == [b"1"], data
    assert used(admin) == before - len(PLAIN)
    assert [m["id"] for m in sync(read)["emails"]] == ["2", "3", "4"]
    call(read, "GET", "mail/1/raw", status=404)
    b.noop()
    assert b.untagged_responses.get("EXPUNGE") == [b"1"], b.untagged_responses
    deliver(PLAIN)
    assert a.select("INBOX")[1] == [b"3"]
    assert a.uid("SEARCH", "ALL")[1] == [b"2 3 4"]
    print("PASS IMAP expunge deletes mail, returns quota and survives redelivery")

    folders(a, b, admin, read)
    deliver(PLAIN.replace(b"Subject: ", b"Subject: Fresh ", 1))
    a.select("INBOX", readonly=True)
    fresh = a.uid("SEARCH", "ALL")[1][0].split()[-1]
    assert a.store("2", "+FLAGS", "(\\Deleted)")[0] == "NO"
    a.uid("FETCH", fresh, "(BODY[])")
    assert b"\\Seen" not in a.uid("FETCH", fresh, "(FLAGS)")[1][0]
    a.logout()
    b.logout()
    print("PASS IMAP refuses changes in read-only mode")

    c = client(ALICE, key, tls=True)
    assert c.select("INBOX")[1] == [b"3"]
    c.logout()
    print("PASS IMAP over TLS")

    smtp(admin, mailbox, send, key)

    tenant = call(admin, "GET", "me")["tenant_id"]
    sql(f"UPDATE tenants SET paused_at=now(),paused_until=now()+interval '1 day' WHERE tenant_id='{tenant}'")
    p = client(ALICE, key)
    assert p.select("INBOX")[0] == "OK"
    p.logout()
    deliver(note(5))
    sql(f"UPDATE tenants SET paused_until=now()-interval '1 minute' WHERE tenant_id='{tenant}'")
    assert "paused" in refused(ALICE, key)
    deliver(note(6), expected=451)
    sql(f"UPDATE tenants SET paused_at=NULL,paused_until=NULL WHERE tenant_id='{tenant}'")
    print("PASS a paused account reads during its grace period, then IMAP stops and new mail is deferred")

    mailbox_user(admin, mailbox)
    memory()

    d = client(ALICE, key)
    d.select("INBOX")
    call(admin, "PUT", f"admin/mailboxes/{mailbox}", {"active": True, "imap": False})
    assert "AUTHORIZATIONFAILED" in refused(ALICE, key)
    d.logout()
    call(admin, "PUT", f"admin/mailboxes/{mailbox}", {"active": True, "imap": True})
    for _ in range(10):
        refused(ALICE, "wrong")
    assert "Too many" in refused(ALICE, key)
    print("PASS IMAP switch off ends access and repeated failures are blocked")


def folders(a, b, admin, read):
    """Folders: standard ones exist, others are made, renamed and deleted,
    and messages are copied, moved and uploaded with their flags and dates."""
    assert b"MOVE SPECIAL-USE" in a.capability()[1][0]
    events = int(sql("SELECT count(*) FROM mail_events"))
    assert a.create("Work/2026")[0] == "OK"
    for name in ("work", "INBOX", "INBOX/x", '"a*b"', "Sent"):
        assert a.create(name)[0] == "NO", name
    assert a.list('""', "Work/%")[1] == [b'(\\HasNoChildren) "/" "Work/2026"']
    assert b'(\\HasChildren) "/" "Work"' in a.list('""', "%")[1]
    assert a.create("R&AOk-sum&AOk-")[0] == "OK"
    typ, data = a.status("Sent", "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN)")
    assert typ == "OK" and re.match(rb'"Sent" \(MESSAGES 0 UIDNEXT 1 UIDVALIDITY \d+ UNSEEN 0\)', data[0]), data
    print("PASS IMAP lists special-use folders, creates nested ones and refuses clashes")

    a.select("INBOX")
    b.select("INBOX")
    before = used(admin)
    sizes = {int(m["id"]): m["size_bytes"] for m in sync(read)["emails"]}
    # imaplib drops response codes from uid(), so these send the command directly.
    typ, data = a._simple_command("UID", "COPY", "2:3", "work/2026")
    found = re.match(rb"\[COPYUID (\d+) 2,3 (\d+),(\d+)\] Copied", data[0])
    assert typ == "OK" and found, data
    copies = [int(found.group(2)), int(found.group(3))]
    assert copies[0] > 4 and copies[1] > copies[0]
    assert used(admin) == before + sizes[2] + sizes[3]
    # The API and its notifications keep to the INBOX.
    assert [m["id"] for m in sync(read)["emails"]] == ["2", "3", "4"]
    assert int(sql("SELECT count(*) FROM mail_events")) == events
    typ, data = a._simple_command("UID", "COPY", "2", "Nowhere")
    assert typ == "NO" and b"TRYCREATE" in data[0]
    print("PASS IMAP COPY stores each message again with COPYUID, counts its storage and stays out of the API")

    date = a.uid("FETCH", "4", "(INTERNALDATE)")[1][0]
    a.store("3", "+FLAGS", "(\\Flagged)")
    typ, data = a.uid("MOVE", "4", "Archive")
    assert typ == "OK", data
    assert re.match(rb"\d+ 4 \d+", a.untagged_responses.get("COPYUID", [b""])[-1]), a.untagged_responses
    assert a.untagged_responses.get("EXPUNGE") == [b"3"], a.untagged_responses
    b.noop()
    assert b.untagged_responses.get("EXPUNGE") == [b"3"], b.untagged_responses
    assert a.select("Archive")[1] == [b"1"]
    moved = a.fetch("1", "(INTERNALDATE FLAGS)")[1][0]
    assert date.split(b"INTERNALDATE ")[1][:28] in moved and b"\\Flagged" in moved, (date, moved)
    assert a.uid("MOVE", "1:*", "Archive")[0] == "NO"
    assert [m["id"] for m in sync(read)["emails"]] == ["2", "3"]
    print("PASS IMAP MOVE keeps the date and flags, reports EXPUNGE to every session, and leaves the INBOX")

    when = '"03-Feb-2026 10:00:00 +0100"'
    typ, data = a.append("Sent", "(\\Seen \\Draft)", when, MIXED)
    assert typ == "OK" and re.match(rb"\[APPENDUID \d+ \d+\] Appended", data[0]), data
    a.select("Sent")
    fetched = a.fetch("1", "(INTERNALDATE FLAGS BODY.PEEK[])")[1]
    assert b'INTERNALDATE "03-Feb-2026 09:00:00 +0000"' in fetched[0][0], fetched
    assert b"\\Seen" in fetched[0][0] and b"\\Draft" in fetched[0][0] and fetched[0][1] == MIXED
    assert a.search(None, "ON", "3-Feb-2026")[1] == [b"1"]
    # Expunging here leaves the INBOX alone.
    a.store("1", "+FLAGS", "(\\Deleted)")
    assert a.expunge()[1] == [b"1"]
    assert a.select("INBOX")[1] == [b"2"]
    typ, data = a.append("Nowhere", None, None, PLAIN)
    assert typ == "NO" and b"TRYCREATE" in data[0]
    print("PASS IMAP APPEND keeps flags and date with APPENDUID, and expunge stays inside the folder")

    tenant = call(admin, "GET", "me")["tenant_id"]
    quota = sql(f"SELECT quota_bytes FROM tenants WHERE tenant_id='{tenant}'")
    sql(f"UPDATE tenants SET quota_bytes=used_bytes+{len(PLAIN) + 10} WHERE tenant_id='{tenant}'")
    typ, data = a.append("Drafts", None, None, MIXED)
    assert typ == "NO" and b"OVERQUOTA" in data[0], data
    held = used(admin)
    typ, data = a._simple_command("UID", "COPY", "2:3", "Drafts")
    assert typ == "NO" and b"OVERQUOTA" in data[0], data
    assert used(admin) == held and a.select("Drafts")[1] == [b"0"]
    sql(f"UPDATE tenants SET quota_bytes={quota} WHERE tenant_id='{tenant}'")
    print("PASS IMAP refuses uploads and copies past the quota and leaves no partial copy")

    assert a.rename("Work", "Jobs")[0] == "OK"
    assert a.select("Jobs/2026")[1] == [b"2"]
    assert a.uid("SEARCH", "ALL")[1] == [f"{copies[0]} {copies[1]}".encode()]
    for name in ("Sent", "Trash"):
        assert a.rename(name, "Other")[0] == "NO" and a.delete(name)[0] == "NO"
    assert a.rename("INBOX", "Old")[0] == "NO" and a.rename("Jobs", "Jobs/2026/x")[0] == "NO"
    assert a.delete("Jobs")[0] == "NO"
    a.select("INBOX")
    before = used(admin)
    assert a.delete("Jobs/2026")[0] == "OK" and a.delete("Jobs")[0] == "OK"
    assert used(admin) == before - sizes[2] - sizes[3]
    assert a.select("Jobs/2026")[0] == "NO"
    assert a.unsubscribe("R&AOk-sum&AOk-")[0] == "OK"
    assert b"R&AOk-sum&AOk-" not in b"".join(a.lsub()[1]) and b"R&AOk-sum&AOk-" in b"".join(a.list()[1])
    assert a.delete("R&AOk-sum&AOk-")[0] == "OK"
    a.select("INBOX")
    print("PASS IMAP renames folders with what is inside, protects special folders, and deleting returns storage")

    def api(method, path, body=None, status=200):
        return call(read, method, path, body, status)
    made = api("POST", "mail/folders", {"name": "Reçus/2026"})
    assert (made["name"], made["display_name"]) == ("Re&AOc-us/2026", "Reçus/2026"), made
    assert b'"Re&AOc-us/2026"' in b"".join(a.list()[1]) and b'"Re&AOc-us"' in b"".join(a.list()[1])
    for bad in ["reçus/2026", "INBOX", "a*b", "/x", " "]:
        api("POST", "mail/folders", {"name": bad}, 409)
    api("PATCH", f"mail/folders/{made['id']}", {"name": "Receipts/2026"})
    named = {f["display_name"]: f for f in api("GET", "mail/folders")["folders"]}
    assert "Receipts/2026" in named and "Receipts" in named and "Reçus/2026" not in named, named
    trash, archive = named["Trash"]["id"], named["Archive"]["id"]
    api("PATCH", f"mail/folders/{trash}", {"name": "Bin"}, 409)
    api("DELETE", f"mail/folders/{named['Receipts']['id']}", None, 409)
    print("PASS the API creates, renames and protects folders, with names mail apps read")

    deliver(PLAIN.replace(b"Subject: ", b"Subject: Doomed ", 1))
    a.noop()
    doomed = api("GET", "mail")["emails"][0]
    assert doomed["subject"] == "Doomed Lunch plans", doomed
    held = used(admin)
    moved = api("POST", f"mail/{doomed['id']}/move", {"folder": trash})
    assert moved["folder_id"] == trash and int(moved["id"]) > int(doomed["id"]), moved
    a.noop()
    assert a.untagged_responses.get("EXPUNGE") == [b"3"], a.untagged_responses
    assert used(admin) == held
    api("GET", f"mail/{doomed['id']}", status=404)
    assert [m["id"] for m in api("GET", f"mail?folder={trash}")["emails"]] == [moved["id"]]
    api("POST", f"mail/{moved['id']}/move", {"folder": "00000000-0000-4000-8000-000000000000"}, 404)
    api("PUT", f"mail/{moved['id']}/seen", {"seen": True})
    a.select("Trash")
    assert b"\\Seen" in a.uid("FETCH", moved["id"], "(FLAGS)")[1][0]
    api("PUT", f"mail/{moved['id']}/seen", {"seen": False})
    a.noop()
    assert b"\\Seen" not in a.uid("FETCH", moved["id"], "(FLAGS)")[1][0]
    first = api("GET", "mail")["emails"][0]
    api("DELETE", f"mail/{first['id']}", None, 409)
    api("DELETE", f"mail/{moved['id']}")
    a.noop()
    assert a.untagged_responses.get("EXPUNGE") == [b"1"], a.untagged_responses
    assert used(admin) == held - doomed["size_bytes"]
    print("PASS the API moves mail with a new ID and EXPUNGE in mail apps, marks it read or unread, and deletes only from Trash")

    sql(f"UPDATE tenants SET quota_bytes=used_bytes WHERE tenant_id='{tenant}'")
    there = api("POST", f"mail/{first['id']}/move", {"folder": archive})
    a.select("Archive")
    typ, data = a._simple_command("UID", "MOVE", there["id"], "INBOX")
    assert typ == "OK", data
    sql(f"UPDATE tenants SET quota_bytes={quota} WHERE tenant_id='{tenant}'")
    a.select("INBOX")
    assert [m["subject"] for m in api("GET", "mail")["emails"]][0] == first["subject"]
    assert len(api("GET", "mail")["emails"]) == 2
    api("DELETE", f"mail/folders/{named['Receipts/2026']['id']}")
    api("DELETE", f"mail/folders/{named['Receipts']['id']}")
    print("PASS moves work in a full mailbox, from the API and from mail apps")

    deliver(PLAIN.replace(b"Subject: ", b"Subject: Old ", 1))
    old = api("GET", "mail")["emails"][0]
    binned = api("POST", f"mail/{old['id']}/move", {"folder": trash})
    deliver(PLAIN.replace(b"Subject: ", b"Subject: Recent ", 1))
    recent = api("GET", "mail")["emails"][0]
    kept = api("POST", f"mail/{recent['id']}/move", {"folder": trash})
    sql(f"UPDATE mail SET received_at=now()-interval '31 days' WHERE email_id={binned['id']} AND mailbox_id=(SELECT mailbox_id FROM mailboxes WHERE address='{ALICE}')")
    before = used(admin)
    cli("cleanup")
    assert [m["id"] for m in api("GET", f"mail?folder={trash}")["emails"]] == [kept["id"]]
    assert used(admin) == before - old["size_bytes"]
    api("DELETE", f"mail/{kept['id']}")
    a.select("INBOX")
    print("PASS Trash is emptied of mail moved there over 30 days ago")


def checks():
    shutil.copytree(ROOT / "config", "config")
    for item in ["lab", "compose.yaml"]:
        shutil.copy(ROOT / item, item)
    os.environ["COMPOSE_PROJECT_NAME"] = "fayimap" + str(os.getpid())
    os.environ["FAY_ACCESS"] = "api,imap"
    os.environ["FAY_IMAP_ADDR"] = f"127.0.0.1:{port()}"
    os.environ["TLS_PORT"] = str(port())
    for name in ("SMTP_PLAIN_PORT", "SMTP_TLS_PORT", "SMTP_STARTTLS_PORT"):
        os.environ[name] = str(port())
    os.environ["FAY_SMTP_ADDR"] = "off"
    os.environ["FAY_SUBMISSION_ADDR"] = "127.0.0.1:" + os.environ["SMTP_PLAIN_PORT"]
    sp.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", "key.pem", "-out", "cert.pem", "-days", "1", "-subj", "/CN=localhost",
            "-addext", "subjectAltName=DNS:localhost"], check=True, capture_output=True)
    cli("migrate")
    tls_env = dict(os.environ, FAY_IMAP_ADDR=f"127.0.0.1:{os.environ['TLS_PORT']}",
                   FAY_IMAP_TLS_CERT="cert.pem", FAY_IMAP_TLS_KEY="key.pem", FAY_IMAP_HOST="localhost",
                   FAY_SMTP_ADDR="127.0.0.1:" + os.environ["SMTP_TLS_PORT"],
                   FAY_SUBMISSION_ADDR="127.0.0.1:" + os.environ["SMTP_STARTTLS_PORT"])
    log = open("imap.log", "w")
    procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"]), sp.Popen([BIN, "imap"], stderr=log),
             sp.Popen([BIN, "imap"], env=tls_env)]
    PROCS[:] = procs
    try:
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
        for addr in (os.environ["FAY_IMAP_ADDR"], tls_env["FAY_IMAP_ADDR"], tls_env["FAY_SMTP_ADDR"],
                     tls_env["FAY_SUBMISSION_ADDR"], os.environ["FAY_SUBMISSION_ADDR"]):
            host, p = addr.rsplit(":", 1)
            wait_for(lambda: socket.socket().connect_ex((host, int(p))) == 0)
        exercise()
    finally:
        lab("down", "-v")
        for proc in procs:
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
    with mock_s3() as config:
        os.environ.update(config)
        run(True, checks)
