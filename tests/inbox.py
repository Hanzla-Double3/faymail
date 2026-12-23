"""Maddy, private LMTP, HTTP and durable storage in disposable environments."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess as sp
import urllib.request

from foundation import BIN, ROOT, call, cli, prepare, run
from storage import mock_s3
from transport import lab, ready, send, wait_for, ALICE, BOB, EXTERNAL


def deliver(raw, to=ALICE, expected=250, disconnect=False, sender="sender@external.test"):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(10)
        sock.connect(".local/sockets/inbox.sock")
        stream = sock.makefile("rb")

        def expect(code):
            while True:
                response = stream.readline()
                assert response.startswith(str(code).encode()), response
                if response[3:4] != b"-":
                    return
        expect(220)
        for line in ["LHLO fixture.test", f"MAIL FROM:<{sender}>", f"RCPT TO:<{to}>"]:
            sock.sendall(line.encode() + b"\r\n")
            expect(250)
        sock.sendall(b"DATA\r\n")
        expect(354)
        sock.sendall(raw.replace(b"\r\n.", b"\r\n..") + b".\r\n")
        if disconnect:
            return
        expect(expected)
        sock.sendall(b"QUIT\r\n")
        expect(221)


def provision(domain, addr):
    admin = json.loads(cli("tenant-create", domain, "5000000"))["token"]
    challenge = call(admin, "POST", "admin/domains", {"domain": domain})
    Path("answer").write_text(json.dumps(challenge["value"]) + "\n")
    call(admin, "POST", f"admin/domains/{domain}/verify")
    mailbox = call(admin, "POST", "admin/mailboxes", {"address": addr})["mailbox_id"]
    keys = [call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": scope})["token"]
            for scope in ("mail:read", "mail:send")]
    return admin, mailbox, *keys


def sync(key, cursor="0", limit=50, status=200):
    return call(key, "POST", "mail/sync", {"last_email_id": cursor, "limit": limit}, status)


def download(key, path):
    url = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/mail/{path}"
    req = urllib.request.Request(url, headers={"Authorization": "Bearer " + key})
    with urllib.request.urlopen(req, timeout=10) as response:
        assert response.headers["X-Content-Type-Options"] == "nosniff"
        assert response.headers["Content-Disposition"].startswith("attachment;")
        return response.read()


def exercise():
    a, mailbox, key, sender = provision("one.test", ALICE)
    b, bob_box, other, _ = provision("two.test", BOB)
    cli("routes-db")
    lab("up", "-d")
    wait_for(ready)
    send("inbound", EXTERNAL, [(ALICE, 250), ("bad@two.test", 550)], "Bcc delivery")
    wait_for(lambda: sync(key)["emails"])
    assert sync(other)["emails"] == []
    assert sync(key)["emails"][0]["subject"] == "Bcc delivery"
    assert call(key, "GET", "mail/1")["text"].startswith(".line one")
    sync(sender, status=403)
    sync(a, status=403)
    sync(key, "-1", status=400)
    sync(key, limit=0, status=400)
    call(other, "GET", "mail/1/raw", status=404)
    call(sender, "GET", "mail/1", status=403)
    print("PASS Maddy to LMTP to sync, Bcc and key isolation")

    raw = (b"From: someone <sender@outside.test>\r\nReply-To: Desk <desk@outside.test>\r\nTo: bob@two.test\r\nSubject: =?utf-8?B?SGVsbG8=?=\r\n"
           b"MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=BOUND\r\n\r\n"
           b"--BOUND\r\nContent-Type: text/plain\r\n\r\nhello\r\n--BOUND\r\nContent-Type: application/octet-stream\r\n"
           b"Content-Disposition: attachment; filename=example.bin\r\nContent-Transfer-Encoding: base64\r\n\r\n"
           b"AAH/\r\n--BOUND--\r\n")
    deliver(raw, disconnect=True)
    wait_for(lambda: sync(key, "1")["emails"])
    deliver(raw)
    assert sync(other)["emails"] == []
    msg = call(key, "GET", "mail/2")
    assert msg["text"].strip() == "hello" and msg["subject"] == "Hello", msg
    assert msg["reply_to"] == "desk@outside.test" and call(key, "GET", "mail/1")["reply_to"] is None
    assert msg["attachments"][0]["name"] == "example.bin"
    assert download(key, "2/attachments/0") == b"\x00\x01\xff"
    assert download(key, "2/raw") == raw
    call(key, "GET", "mail/2/attachments/1", status=404)
    call(other, "GET", "mail/2/attachments/0", status=404)
    assert len(sync(key)["emails"]) == 2
    broken = b"From: x@y.test\r\nContent-Type: multipart/mixed; boundary=missing\r\n\r\ninvalid\r\n"
    deliver(broken)
    assert call(key, "GET", "mail/3")["parse_warning"]
    assert download(key, "3/raw") == broken
    print("PASS lost acknowledgement, MIME, attachment bytes and malformed mail")

    def note(n):
        return f"Subject: item {n}\r\n\r\ncontent\r\n".encode()
    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(deliver, [note(i) for i in range(12)] + [note(42)] * 4))
    cursor, ids = "0", []
    while True:
        page = sync(key, cursor, 3)
        ids.extend(int(x["id"]) for x in page["emails"])
        cursor = page["next_last_email_id"]
        if not page["has_more"]:
            break
    assert ids == list(range(1, 17)), ids
    assert sync(key, cursor) == {"emails": [], "next_last_email_id": cursor, "has_more": False}
    assert call(a, "GET", "admin")["tenant"]["used_bytes"] == sum(x["size_bytes"] for x in sync(key)["emails"])
    print("PASS concurrent delivery, duplicate races, cursor pagination and empty pages")

    settings = "admin/mailboxes/" + mailbox
    recover = settings + "/recover"
    used = call(a, "GET", "admin")["tenant"]["used_bytes"]
    call(a, "PUT", settings, {"active": True, "quota_bytes": used + len(note(50))})
    with ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(deliver, [note(50), note(51)]))
    assert len(sync(key, cursor)["emails"]) == 1
    assert call(a, "GET", "admin")["recovery"][0]["messages"] == 1
    call(b, "POST", recover, status=404)
    assert call(a, "POST", recover)["released"] == 0
    call(a, "PUT", settings, {"active": True, "quota_bytes": None})
    call(a, "PUT", "admin/quota", {"quota_bytes": 1})
    deliver(note(52))
    deliver(note(52))
    assert call(a, "GET", "admin")["recovery"][0]["messages"] == 2
    deliver(b"Subject: full\r\n\r\n" + b"x" * 1024 + b"\r\n", expected=452)
    deliver(note(52), BOB)
    assert len(sync(other)["emails"]) == 1
    assert download(other, "1/raw") == note(52)
    call(a, "PUT", "admin/quota", {"quota_bytes": 5000000})
    assert call(a, "POST", recover) == {"released": 2, "remaining": 0}
    assert sync(key)["next_last_email_id"] == "19"
    assert call(a, "GET", "admin")["tenant"]["used_bytes"] == sum(x["size_bytes"] for x in sync(key)["emails"])
    print("PASS atomic quota checks, bounded recovery, redelivery and tenant isolation")
    cli("cleanup")
    if os.environ.get("FAY_STORAGE") != "s3":
        files = list(Path(".local/objects").rglob("*.eml"))
        assert len(files) == 20, len(files)
        obj = next(p for p in files if p.read_bytes() == raw)
        obj.write_bytes(b"corrupt")
        call(key, "GET", "mail/2/raw", status=503)
        obj.write_bytes(raw)

        # Simulate a failed write and a later operator cleanup of the abandoned stage.
        root = Path(".local/objects")
        root.rename(".local/saved")
        root.touch()
        try:
            deliver(note(77), expected=451)
            assert sync(key, "19")["emails"] == []
        finally:
            root.unlink()
            Path(".local/saved").rename(root)
        def sql(statement):
            return sp.check_output([
                "docker", "exec", f"fayfoundation{os.getpid()}-db-1", "psql",
                "-U", "fay_owner", "-d", "faymail", "-v", "ON_ERROR_STOP=1", "-Atc", statement
            ], text=True).strip()
        assert sql("SELECT count(*) FROM mail_events") == "20"
        assert sql("SELECT count(*) FROM mail WHERE state='uploading'") == "1"
        sql("UPDATE mail SET received_at=now()-interval '25 hours' WHERE state='uploading'")
        assert "Removed 1" in cli("cleanup")
        assert sql("SELECT count(*) FROM mail") == "20"
        deliver(note(77))
        assert download(key,"20/raw") == note(77)
        print("PASS checksum failure, failed write, orphan cleanup and outbox count")

    sibling = call(a, "POST", "admin/mailboxes", {"address": "another@one.test"})["mailbox_id"]
    sibling_key = call(a, "POST", "admin/keys", {"mailbox_id": sibling, "scope": "mail:read"})["token"]
    assert sync(sibling_key)["emails"] == []
    call(sibling_key, "GET", "mail/2/raw", status=404)
    call(sibling_key, "GET", "mail/2/attachments/0", status=404)
    call(a, "PUT", "admin/mailboxes/" + sibling, {"active": False})
    deliver(note(80), "another@one.test")
    call(a, "PUT", "admin/mailboxes/" + sibling, {"active": True})
    assert sync(sibling_key)["emails"] == []
    assert call(a, "POST", "admin/mailboxes/" + sibling + "/recover")["released"] == 1
    assert download(sibling_key, "1/raw") == note(80)
    print("PASS same-tenant mailbox isolation and stale route recovery")
    aliases(a, b, bob_box, other)


def accepted(recipients, subject):
    """Maddy reloads its tables a few seconds after the files change."""
    try:
        send("inbound", EXTERNAL, recipients, subject)
        return True
    except AssertionError:
        return False


def aliases(a, b, bob_box, other):
    codes = call(b, "POST", "admin/mailboxes", {"address": "codes@two.test", "receives": False})["mailbox_id"]
    sales = call(b, "POST", "admin/aliases", {"address": "Sales@two.test", "mailbox_id": bob_box})
    assert sales["address"] == "sales@two.test", sales
    for body, error in [({"address": BOB, "mailbox_id": bob_box}, "address_taken"),
                        ({"address": "sales@two.test", "mailbox_id": bob_box}, "address_taken"),
                        ({"address": "help@two.test", "mailbox_id": codes}, "mailbox_sends_only"),
                        ({"address": "help@one.test", "mailbox_id": bob_box}, "domain_not_verified")]:
        assert call(b, "POST", "admin/aliases", body, 409)["error"] == error, body
    call(b, "POST", "admin/aliases", {"address": "not an address", "mailbox_id": bob_box}, 400)
    call(a, "POST", "admin/aliases", {"address": "help@one.test", "mailbox_id": bob_box}, 404)
    call(b, "POST", "admin/mailboxes", {"address": "sales@two.test"}, 409)
    call(a, "DELETE", "admin/aliases/" + sales["alias_id"], status=404)
    assert call(a, "GET", "admin")["aliases"] == []
    listed = call(b, "GET", "admin")["aliases"]
    assert [(x["address"], x["mailbox_id"]) for x in listed] == [("sales@two.test", bob_box)], listed
    print("PASS aliases: one address per mailbox or alias, receiving mailboxes, own verified domains")

    catch_all = "admin/domains/two.test/catch-all"
    assert call(b, "PUT", catch_all, {"mailbox_id": codes}, 409)["error"] == "mailbox_sends_only"
    call(a, "PUT", catch_all, {"mailbox_id": bob_box}, 404)
    domain = lambda: next(d for d in call(b, "GET", "admin")["domains"] if d["domain"] == "two.test")
    assert domain()["catch_all"] is None
    call(b, "PUT", catch_all, {"mailbox_id": bob_box})
    assert domain()["catch_all"] == bob_box
    cli("routes-db")
    routes = Path(".local/routes")
    assert (routes / "catchall").read_text() == "two.test\n"
    assert "codes@two.test\n" in (routes / "closed").read_text()
    assert "sales@two.test\n" in (routes / "recipients").read_text()
    seen = len(sync(other)["emails"])
    wait_for(lambda: accepted([("made-up@two.test", 250), ("codes@two.test", 550), ("nobody@one.test", 550)], "Catch-all"), 40)
    send("inbound", EXTERNAL, [("sales@two.test", 250)], "Alias")
    # The same message to two addresses of one mailbox is kept once.
    send("inbound", EXTERNAL, [("sales@two.test", 250), (BOB, 250)], "Both")
    wait_for(lambda: len(sync(other)["emails"]) == seen + 3)
    assert sorted(m["subject"] for m in sync(other)["emails"][seen:]) == ["Alias", "Both", "Catch-all"]
    print("PASS Maddy delivers aliases and the catch-all; send-only addresses still refuse mail")

    call(b, "PUT", catch_all, {"mailbox_id": None})
    call(b, "DELETE", "admin/aliases/" + sales["alias_id"])
    call(b, "DELETE", "admin/aliases/" + sales["alias_id"], status=404)
    cli("routes-db")
    assert (routes / "catchall").read_text() == ""
    assert "sales@two.test" not in (routes / "recipients").read_text()
    wait_for(lambda: accepted([("sales@two.test", 550), ("made-up@two.test", 550), (BOB, 250)], "After removal"), 40)
    actions = [x["action"] for x in call(b, "GET", "admin")["audit"]]
    for action in ["alias.created", "alias.removed", "domain.catch_all_on", "domain.catch_all_off"]:
        assert action in actions, actions
    print("PASS removing an alias or the catch-all refuses its mail again")


def checks():
    shutil.copytree(ROOT / "config", "config")
    for item in ["lab", "compose.yaml"]:
        shutil.copy(ROOT / item, item)
    os.environ["COMPOSE_PROJECT_NAME"] = "fayinbox" + str(os.getpid())
    os.environ["FAY_RECOVERY_BYTES"] = "1024"
    cli("migrate")
    receiver = sp.Popen([BIN, "receive"])
    api = sp.Popen([BIN, "api"])
    try:
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
        exercise()
    finally:
        lab("down", "-v")
        for proc in [receiver, api]:
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
    with mock_s3() as config:
        os.environ.update(config)
        run(True, checks)
