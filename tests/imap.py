"""IMAP access against disposable environments, with local and S3 storage."""
import imaplib
import json
import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess as sp
import time
import urllib.error
import urllib.request

from foundation import BIN, ROOT, call, cli, port, prepare, run
from inbox import deliver, provision, sync
from storage import mock_s3
from transport import lab, wait_for

ALICE = "alice@one.test"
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


def used(admin):
    return call(admin, "GET", "admin")["tenant"]["used_bytes"]


def exercise():
    admin, mailbox, read, send = provision("one.test", ALICE)
    for raw in (PLAIN, MIXED, note(1)):
        deliver(raw)
    key = call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": "mail:imap"})["token"]
    assert "AUTHORIZATIONFAILED" in refused(ALICE, key)
    call(admin, "PUT", f"admin/mailboxes/{mailbox}", {"active": True, "imap": True})
    assert call(admin, "GET", "admin")["access"]["imap"]["port"] == int(os.environ["FAY_IMAP_ADDR"].rsplit(":", 1)[1])
    altered = key[:-1] + ("1" if key[-1] == "0" else "0")
    for user, password in [(ALICE, read), ("bob@one.test", key), (ALICE, altered), (ALICE, "x")]:
        assert "AUTHENTICATIONFAILED" in refused(user, password)
    assert session_status(key) == 403
    call(key, "POST", "mail/sync", {"last_email_id": "0"}, 403)
    print("PASS IMAP keys are separate, bound to one mailbox and need the switch")

    a = client(ALICE.upper(), key)
    assert b"IDLE" in a.capability()[1][0]
    typ, data = a.select("INBOX")
    assert typ == "OK" and data == [b"3"], data
    assert a.response("UIDVALIDITY")[1][0].isdigit()
    assert a.list()[1] == [b'(\\HasNoChildren) "/" INBOX']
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

    assert a.copy("2", "Archive")[0] == "NO"
    assert a.create("Archive")[0] == "NO"
    assert a.append("INBOX", None, None, PLAIN)[0] == "NO"
    a.select("INBOX", readonly=True)
    assert a.store("2", "+FLAGS", "(\\Deleted)")[0] == "NO"
    a.uid("FETCH", "4", "(BODY[])")
    assert b"\\Seen" not in a.uid("FETCH", "4", "(FLAGS)")[1][0]
    a.logout()
    b.logout()
    print("PASS IMAP refuses folders, uploads and changes in read-only mode")

    c = client(ALICE, key, tls=True)
    assert c.select("INBOX")[1] == [b"3"]
    c.logout()
    print("PASS IMAP over TLS")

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


def checks():
    shutil.copytree(ROOT / "config", "config")
    for item in ["lab", "compose.yaml"]:
        shutil.copy(ROOT / item, item)
    os.environ["COMPOSE_PROJECT_NAME"] = "fayimap" + str(os.getpid())
    os.environ["FAY_ACCESS"] = "api,imap"
    os.environ["FAY_IMAP_ADDR"] = f"127.0.0.1:{port()}"
    os.environ["TLS_PORT"] = str(port())
    sp.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", "key.pem", "-out", "cert.pem", "-days", "1", "-subj", "/CN=localhost",
            "-addext", "subjectAltName=DNS:localhost"], check=True, capture_output=True)
    cli("migrate")
    tls_env = dict(os.environ, FAY_IMAP_ADDR=f"127.0.0.1:{os.environ['TLS_PORT']}",
                   FAY_IMAP_TLS_CERT="cert.pem", FAY_IMAP_TLS_KEY="key.pem")
    procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"]), sp.Popen([BIN, "imap"]),
             sp.Popen([BIN, "imap"], env=tls_env)]
    try:
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
        for addr in (os.environ["FAY_IMAP_ADDR"], tls_env["FAY_IMAP_ADDR"]):
            host, p = addr.rsplit(":", 1)
            wait_for(lambda: socket.socket().connect_ex((host, int(p))) == 0)
        exercise()
    finally:
        lab("down")
        for proc in procs:
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
    with mock_s3() as config:
        os.environ.update(config)
        run(True, checks)
