"""Auto-forward: confirmation, limits, loops, what arrives and what stays.

Mail comes in over LMTP and leaves through a generated relay to the fake
provider of the sending suite. No live provider.
"""
import base64
from datetime import datetime, timedelta, timezone
import email
import email.policy
import json
import os
from pathlib import Path
import re
import subprocess as sp
import urllib.error
import urllib.parse
import urllib.request

from foundation import BIN, call, cli, prepare, run
from inbox import deliver, provision, sync
from sending import LAB, Worker, laboratory, relay, resend_event, sql
from transport import ALICE, wait_for

EDGE = "edge.example.test"
PASS = f"Authentication-Results: {EDGE}; spf=pass; dkim=pass; dmarc=pass\r\n"
OUT = "ann@outside.test"
BODY = ("--B\r\nContent-Type: text/plain\r\n\r\nhello  \r\n.dot\r\n--B\r\nContent-Type: application/octet-stream\r\n"
        "Content-Disposition: attachment; filename=a.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nAAH/\r\n--B--\r\n")


def message(subject, results=PASS, head="", to=ALICE, author="Cee <cee@c.test>"):
    return (f"{results}Received: from c.test by {EDGE}\r\n{head}From: {author}\r\nTo: {to}\r\nSubject: {subject}\r\n"
            f"Message-ID: <{subject.replace(' ', '-')}@c.test>\r\nMIME-Version: 1.0\r\n"
            f"Content-Type: multipart/mixed; boundary=B\r\n\r\n{BODY}").encode()


def out(subject=None, to=None):
    """What reached the provider, oldest first."""
    found = [json.loads(p.read_text()) for p in sorted((LAB / "out").glob("*.json"))]
    for m in found:
        m["mail"] = email.message_from_string(m["raw"], policy=email.policy.default)
    return [m for m in found if (subject is None or m["mail"]["Subject"] == subject) and (to is None or m["to"] == [to])]


def job(subject):
    """State and reason of the message's forwards, one line for each target."""
    return sql("SELECT coalesce(string_agg(j.state||':'||coalesce(j.reason,''),',' ORDER BY f.address),'') FROM forward_jobs j "
               "JOIN forward_targets f USING(tenant_id,target_id) WHERE j.checksum IN "
               f"(SELECT checksum FROM mail WHERE metadata->>'subject'='{subject}')")


def ends(subject, wanted):
    try:
        wait_for(lambda: job(subject) == wanted, 30)
    except TimeoutError:
        raise AssertionError((subject, wanted, job(subject)))


def link(path, action=None, status=200, raw=None):
    data = raw if raw is not None else urllib.parse.urlencode({"action": action}).encode() if action else None
    try:
        res = urllib.request.urlopen(urllib.request.Request(path, data=data), timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    page = res.read().decode()
    assert res.status == status, (path, res.status, page)
    return page


def confirmation(address, nth=0):
    """The link in the mail that asks an address."""
    wait_for(lambda: len(out(f"Confirm forwarding from {ALICE}", address)) > nth)
    text = out(f"Confirm forwarding from {ALICE}", address)[nth]["mail"].get_content()
    return re.search(r"http://\S+/f/\S+", text)[0]


def refused(key, method, path, body, status, error):
    value = call(key, method, path, body, status)
    assert value["error"] == error, value


class Server:
    def start(self, **env):
        self.proc = sp.Popen([BIN, "api"], env={**os.environ, "FAY_EDGE_HOSTNAME": EDGE, **env})

        def up():
            try:
                return call("bad", "GET", "me", status=401)
            except urllib.error.URLError:
                return False
        wait_for(up)

    def stop(self):
        self.proc.terminate()
        self.proc.wait()


def exercise(server):
    a, alice, reader, _ = provision("one.test", ALICE)
    b, *_ = provision("two.test", "bob@two.test")
    one = call(a, "GET", "me")["tenant_id"]
    path = f"admin/mailboxes/{alice}/forwarding"
    archive = call(a, "POST", "admin/mailboxes", {"address": "archive@one.test"})["mailbox_id"]
    third = call(a, "POST", "admin/mailboxes", {"address": "third@one.test"})["mailbox_id"]
    codes = call(a, "POST", "admin/mailboxes", {"address": "codes@one.test", "receives": False})["mailbox_id"]
    key = lambda box: call(a, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read"})["token"]
    archived, third_key = key(archive), key(third)
    subjects = lambda k: [m["subject"] for m in sync(k)["emails"]]
    secret = "whsec_" + base64.b64encode(os.urandom(24)).decode()
    call(a, "PUT", "admin/relay", {"provider": "resend", "password": "key-one"})
    call(a, "PUT", "admin/callbacks", {"provider": "resend", "signing_secret": secret})
    system = call(a, "POST", "admin/keys", {"mailbox_id": third, "scope": "mail:send"})["token"]
    sql(f"UPDATE tenants SET owner_email='owner@own.test' WHERE tenant_id='{one}'")
    relay("up", "-d", "provider")
    relay("apply")
    wait_for(lambda: call(a, "GET", "admin")["relay_active"] is True)
    server.stop()
    server.start(FAY_SYSTEM_SEND_KEY=system)

    # Who may set it up, and where to.
    call(reader, "GET", path, status=403)
    call(b, "GET", path, status=404)
    call(b, "PUT", path, {"keep": False}, 404)
    refused(b, "POST", path + "/targets", {"address": OUT}, 404, "not_found")
    for bad in ["", "no address", "a@b.test\r\nBcc: x@y.test"]:
        refused(a, "POST", path + "/targets", {"address": bad}, 400, "invalid_request")
    refused(a, "POST", path + "/targets", {"address": "nobody@one.test"}, 409, "no_such_mailbox")
    refused(a, "POST", path + "/targets", {"address": "codes@one.test"}, 409, "no_such_mailbox")
    refused(a, "POST", path + "/targets", {"address": ALICE}, 409, "forwarding_loop")
    refused(a, "POST", f"admin/mailboxes/{codes}/forwarding/targets", {"address": OUT}, 409, "mailbox_sends_only")
    print("PASS only the account's admin sets up forwarding, to addresses that exist")

    # A mailbox of the same account: at once, unchanged, not sent by the provider.
    added = call(a, "POST", path + "/targets", {"address": "Archive@one.test"})
    assert [(t["address"], t["inside"], t["state"]) for t in added["targets"]] == [("archive@one.test", True, "active")], added
    call(a, "POST", f"admin/mailboxes/{archive}/forwarding/targets", {"address": "third@one.test"})
    refused(a, "POST", f"admin/mailboxes/{third}/forwarding/targets", {"address": ALICE}, 409, "forwarding_loop")
    raw = message("Direct")
    deliver(raw)
    ends("Direct", "done:,done:")
    assert "Direct" in subjects(archived) and "Direct" in subjects(third_key) and "Direct" in subjects(reader)
    got = download_raw(archived, "Direct")
    assert got.endswith(raw) and got[:-len(raw)] == f"X-FayMail-Forwarded: {alice}\r\n".encode(), got[:200]
    assert download_raw(third_key, "Direct").count(b"X-FayMail-Forwarded") == 2
    deliver(message("Direct unchecked", ""))
    deliver(message("Direct forged", PASS.replace("pass", "fail")))
    ends("Direct unchecked", "done:,done:")
    ends("Direct forged", "kept:not_authenticated")
    assert out("Direct") == []
    print("PASS mailboxes of one account get mail directly, in a chain but never in a circle")
    for box in (alice, archive):
        for t in call(a, "GET", f"admin/mailboxes/{box}/forwarding")["targets"]:
            call(a, "DELETE", "admin/forwarding/" + t["target_id"])

    # An outside address must agree first.
    asked = call(a, "POST", path + "/targets", {"address": OUT})
    target = asked["targets"][0]
    assert (target["state"], target["inside"], asked["outside"]) == ("asked", False, {"available": True, "reason": None}), asked
    call(a, "POST", path + "/targets", {"address": OUT}, 409)
    refused(a, "POST", f"admin/forwarding/{target['target_id']}/again", {}, 429, "asked_today")
    call(b, "DELETE", "admin/forwarding/" + target["target_id"], status=404)
    # Until it agrees it hears from this account once a day, whichever mailbox asks.
    second = f"admin/mailboxes/{archive}/forwarding"
    limit = call(a, "POST", second + "/targets", {"address": OUT}, 429)
    ends_in = datetime.fromisoformat(limit["again_at"]) - datetime.now(timezone.utc)
    assert (limit["error"], limit["confirm_first"]) == ("asked_today", True) and timedelta(hours=23) < ends_in <= timedelta(hours=24), limit
    assert call(a, "GET", second)["targets"] == []
    deliver(message("Before consent"))
    url = confirmation(OUT)
    assert "Confirm forwarding" in link(url) and "Confirm forwarding" in link(url), "opening the link changes nothing"
    link(url[:-1] + ("A" if url[-1] != "A" else "B"), status=404)
    link(url, "nonsense", 404)
    assert "Forwarding is on" in link(url, "confirm")
    assert job("Before consent") == "" and out("Before consent") == []
    print("PASS an outside address gets nothing until it confirms, and opening the link is not enough")

    # It agreed for one mailbox, so another may ask at once, and it agrees to each.
    [other] = call(a, "POST", second + "/targets", {"address": OUT})["targets"]
    assert other["state"] == "asked", other
    again = f"admin/forwarding/{other['target_id']}/again"
    assert call(a, "POST", again, {}, 429)["confirm_first"] is False
    call(a, "DELETE", "admin/forwarding/" + other["target_id"])
    refused(a, "POST", second + "/targets", {"address": OUT}, 429, "asked_today")
    asks = lambda: sql(f"SELECT count(*) FROM sends WHERE starts_with(idempotency_key,'forward-ask:{OUT}')")
    assert asks() == "2", "removing it and adding it again sends no more mail"
    # Ten a day for the account: the oldest of the ten says when there is room.
    sql("INSERT INTO sends(tenant_id,mailbox_id,key_id,idempotency_key,request_digest,recipients,status,created_at) SELECT tenant_id,mailbox_id,key_id,"
        "'forward-ask:full'||n,request_digest,ARRAY['full'||n||'@outside.test'],'accepted',now()-n*interval '2 hours' "
        f"FROM sends,generate_series(1,8) n WHERE starts_with(idempotency_key,'forward-ask:{OUT}') AND mailbox_id='{alice}'")
    limit = call(a, "POST", second + "/targets", {"address": "eleventh@outside.test"}, 429)
    ends_in = datetime.fromisoformat(limit["again_at"]) - datetime.now(timezone.utc)
    assert limit["error"] == "too_many_confirmations" and timedelta(hours=7.9) < ends_in < timedelta(hours=8.1), limit
    sql("DELETE FROM sends WHERE starts_with(idempotency_key,'forward-ask:full')")
    print("PASS an address that confirmed can be asked for another mailbox at once, each mailbox once a day")

    # What arrives there.
    hostile = ("X-SES-CONFIGURATION-SET: theirs\r\nResend-Idempotency-Key: theirs\r\nDKIM-Signature: v=1; d=c.test\r\n"
               "List-Unsubscribe: <https://c.test/u>\r\nReply-To: Desk <desk@c.test>\r\nReferences: <old@c.test>\r\n"
               "X-Custom: kept\r\nBcc: hidden@c.test\r\nReturn-Path: <cee@c.test>\r\n")
    deliver(message("Outside", head=hostile), sender="cee@c.test")
    wait_for(lambda: out("Outside"))
    [sent] = out("Outside")
    mail = sent["mail"]
    assert sent["to"] == [OUT] and f"<{ALICE}>" in sent["from"], sent["from"]
    assert (mail["From"].addresses[0].addr_spec, mail["From"].addresses[0].display_name) == (ALICE, "Cee via alice"), mail["From"]
    assert mail["Reply-To"].addresses[0].addr_spec == "desk@c.test" and mail["To"] == ALICE
    assert mail["References"].split() == ["<old@c.test>", "<Outside@c.test>"], mail["References"]
    assert mail["X-Custom"] == "kept" and mail["X-Forwarded-To"] == OUT and mail["X-Original-From"] == "cee@c.test"
    assert mail["X-FayMail-Forwarded"] == alice
    for gone in ["X-SES-CONFIGURATION-SET", "DKIM-Signature", "Bcc", "Return-Path", "Authentication-Results"]:
        assert mail[gone] is None, gone
    assert "theirs" not in sent["raw"] and mail.get_all("List-Unsubscribe") == [f"<{url}>"], mail.get_all("List-Unsubscribe")
    assert mail["List-Unsubscribe-Post"] == "List-Unsubscribe=One-Click"
    assert sent["raw"].split("\r\n\r\n", 1)[1] == BODY, "the body is the original's, byte for byte"
    ends("Outside", "sent:")
    sent_id = sql("SELECT send_id FROM forward_jobs WHERE state='sent'")
    assert resend_event(one, secret, "delivered", sent_id, to=OUT)["matched"]
    ends("Outside", "done:")
    print("PASS the copy is from the mailbox, answers go to the author, the body is untouched")

    # What stays: loops, bounces, spam and unproven senders.
    returned = sent["raw"].encode()
    deliver(PASS.encode() + b"Received: from outside.test by edge\r\n" + returned.replace(b"Subject: Outside", b"Subject: Round trip"),
            sender=OUT)
    ends("Round trip", "kept:loop")
    stripped = b"\r\n".join(l for l in returned.split(b"\r\n") if not l.startswith((b"X-FayMail-Forwarded", b"X-Forwarded-To")))
    assert b"X-FayMail" not in stripped
    deliver(PASS.encode() + b"Received: from outside.test by edge\r\n" + stripped.replace(b"Subject: Outside", b"Subject: Round trip bare"),
            sender=OUT)
    ends("Round trip bare", "kept:loop")
    for subject, wanted, args, sender in [
            ("Null sender", "bounce", {}, ""),
            ("Unproven", "not_authenticated", {"results": PASS.replace("dmarc=pass", "dmarc=fail")}, "x@c.test"),
            ("No results", "unchecked", {"results": ""}, "x@c.test"),
            ("Their results", "unchecked", {"results": PASS.replace(EDGE, "mx.c.test")}, "x@c.test"),
            ("Spam", "spam", {"results": "X-Spam-Flag: YES\r\n" + PASS}, "x@c.test"),
            ("Many hops", "loop", {"head": "X-FayMail-Forwarded: 00000000-0000-4000-8000-000000000000\r\n" * 3}, "x@c.test")]:
        deliver(message(subject, **args), sender=sender)
        ends(subject, "kept:" + wanted)
    call(a, "PUT", "admin/domains/one.test/catch-all", {"mailbox_id": alice})
    deliver(message("Guessed", to="guess@one.test"), to="guess@one.test")
    ends("Guessed", "kept:catch_all")
    call(a, "PUT", "admin/domains/one.test/catch-all", {"mailbox_id": None})
    view = call(a, "GET", path)
    assert view["not_forwarded"] == {"loop": 3, "bounce": 1, "not_authenticated": 1, "unchecked": 2, "spam": 1, "catch_all": 1}, view
    assert view["sent_today"] == 1, view
    for m in out():
        assert m["to"] != [OUT] or m["mail"]["Subject"] in ("Outside", f"Confirm forwarding from {ALICE}", "Confirm forwarding from archive@one.test"), m["mail"]["Subject"]
    print("PASS a message that comes back is not forwarded again, even without our header; bounces, spam and forged mail stay")

    # Keep off: only mail that arrives from then on, and only once every target has it.
    call(a, "PUT", path, {"keep": False})
    inbox = lambda: [m["subject"] for m in call(reader, "GET", "mail")["emails"]]
    before = inbox()
    call(a, "POST", path + "/targets", {"address": "archive@one.test"})
    deliver(message("Leaves"))
    ends("Leaves", "sent:,done:")
    assert "Leaves" in inbox(), "one target does not have it yet"
    [leaving] = sql("SELECT send_id FROM forward_jobs WHERE state='sent'").split()
    resend_event(one, secret, "delivered", leaving, to=OUT)
    wait_for(lambda: "Leaves" not in inbox())
    assert inbox() == before, "mail from before the switch stays"
    assert sql("SELECT count(*) FROM mail JOIN folders USING(tenant_id,folder_id) WHERE special='trash' AND metadata->>'subject'='Leaves'") == "1"
    other = call(a, "POST", path + "/targets", {"address": "slow@outside.test"})
    deliver(message("One has not agreed"))
    ends("One has not agreed", "sent:,done:")
    [waiting] = sql("SELECT send_id FROM forward_jobs WHERE state='sent'").split()
    resend_event(one, secret, "delivered", waiting, to=OUT)
    ends("One has not agreed", "done:,done:")
    slow = next(t for t in other["targets"] if t["address"] == "slow@outside.test")["target_id"]
    call(a, "DELETE", "admin/forwarding/" + slow)
    deliver(message("Fails at one", PASS.replace("pass", "fail")))
    ends("Fails at one", "kept:not_authenticated,kept:not_authenticated")
    deliver(message("Marker"))
    ends("Marker", "sent:,done:")
    resend_event(one, secret, "delivered", sql("SELECT send_id FROM forward_jobs WHERE state='sent'"), to=OUT)
    wait_for(lambda: "Marker" not in inbox())
    assert {"One has not agreed", "Fails at one"} <= set(inbox()), inbox()
    call(a, "PUT", path, {"keep": True})
    print("PASS without a kept copy, mail leaves the inbox only when every target has it; older mail is never touched")

    # The operator's switch, also for mail already queued.
    platform = json.loads(cli("platform-key"))["token"]
    switch = f"platform/tenants/{one}/forwarding"
    call(a, "PUT", switch, {"outside": False}, 401)
    worker = server.worker
    worker.kill()
    deliver(message("Switched off"))
    ends("Switched off", "sent:,done:")
    call(platform, "PUT", switch, {"outside": False})
    worker.start()
    ends("Switched off", "kept:forward_stopped,done:")
    view = call(a, "GET", path)
    assert view["outside"] == {"available": False, "reason": "operator"}, view
    assert {t["address"]: (t["state"], t["reason"]) for t in view["targets"]}[OUT] == ("paused", "operator"), view
    refused(a, "POST", path + "/targets", {"address": "new@outside.test"}, 403, "outside_forwarding_off")
    refused(a, "POST", f"admin/forwarding/{target['target_id']}/again", {}, 403, "outside_forwarding_off")
    assert "Forwarding is paused" in link(url)
    call(platform, "PUT", switch, {"outside": True})
    assert "Forwarding is on" in link(url)
    # The switch alone, without the pause it causes, is enough for the worker.
    worker.kill()
    deliver(message("Switched off late"))
    ends("Switched off late", "sent:,done:")
    sql(f"UPDATE tenants SET forward_outside=false WHERE tenant_id='{one}'")
    worker.start()
    ends("Switched off late", "kept:forward_stopped,done:")
    sql(f"UPDATE tenants SET forward_outside=NULL WHERE tenant_id='{one}'")
    assert out("Switched off") == out("Switched off late") == []
    # Confirming while it is off must not start anything.
    call(a, "POST", path + "/targets", {"address": "late@outside.test"})
    late = confirmation("late@outside.test")
    call(platform, "PUT", switch, {"outside": False})
    assert "Forwarding is paused" in link(late, "confirm")
    call(platform, "PUT", switch, {"outside": True})
    assert "Forwarding is on" in link(late)
    print("PASS the operator's switch is checked again right before sending, and at the confirmation")

    # The daily limit of one mailbox.
    server.stop()
    today = call_after(server, a, path, FAY_SYSTEM_SEND_KEY=system)["sent_today"]
    server.stop()
    server.start(FAY_SYSTEM_SEND_KEY=system, FAY_FORWARD_DAILY=str(today + 1))
    deliver(message("Over the limit"))
    wait_for(lambda: sorted(job("Over the limit").split(",")) == ["done:", "sent:", "waiting:forward_limit"])
    assert call(a, "GET", path)["daily_limit"] == today + 1
    server.stop()
    server.start(FAY_SYSTEM_SEND_KEY=system)
    sql("UPDATE forward_jobs SET next_attempt_at=now() WHERE state='waiting'")
    wait_for(lambda: len(out("Over the limit")) == 2)
    # After a day it stays in the inbox instead.
    server.stop()
    server.start(FAY_SYSTEM_SEND_KEY=system, FAY_FORWARD_DAILY="0")
    deliver(message("Too late"))
    wait_for(lambda: job("Too late").count("waiting:forward_limit") == 2)
    sql("UPDATE forward_jobs SET next_attempt_at=now(),created_at=now()-interval '25 hours' WHERE state='waiting'")
    wait_for(lambda: job("Too late").count("kept:too_late") == 2)
    assert out("Too late") == []
    server.stop()
    server.start(FAY_SYSTEM_SEND_KEY=system)
    print("PASS the daily limit delays forwards and after a day gives up")

    # A bounce pauses, an admin resumes; the person behind the address stops for good.
    deliver(message("Bounces"))
    wait_for(lambda: out("Bounces", OUT))
    bounced = sql(f"SELECT send_id FROM sends WHERE recipients[1]='{OUT}' ORDER BY created_at DESC LIMIT 1")
    resend_event(one, secret, "bounced", bounced, to=OUT, bounce={"type": "Permanent", "subType": "General", "message": "gone"})
    state = lambda address: next((t["state"], t["reason"]) for t in call(a, "GET", path)["targets"] if t["address"] == address)
    assert state(OUT) == ("paused", "bounced"), state(OUT)
    call(a, "POST", f"admin/forwarding/{target['target_id']}/again", {})
    assert state(OUT) == ("active", None)
    deliver(message("Resumed"))
    wait_for(lambda: out("Resumed", OUT))
    # Without a Reply-To of its own, an answer goes to the author, not to the mailbox.
    assert [r.addr_spec for r in out("Resumed", OUT)[0]["mail"]["Reply-To"].addresses] == ["cee@c.test"]
    # What a mail app's unsubscribe button posts.
    assert "Forwarding is stopped" in link(url, raw=b"List-Unsubscribe=One-Click")
    assert state(OUT) == ("stopped", "stopped")
    refused(a, "POST", f"admin/forwarding/{target['target_id']}/again", {}, 429, "asked_today")
    link(late, "block")
    assert state("late@outside.test") == ("stopped", "blocked")
    late_id = next(t["target_id"] for t in call(a, "GET", path)["targets"] if t["address"] == "late@outside.test")
    sql("UPDATE sends SET created_at=created_at-interval '2 days' WHERE starts_with(idempotency_key,'forward-ask:')")
    refused(a, "POST", f"admin/forwarding/{late_id}/again", {}, 409, "address_declined")
    refused(a, "POST", second + "/targets", {"address": "late@outside.test"}, 409, "address_declined")
    assert "Forwarding is stopped" in link(late, "confirm"), "an old confirmation cannot undo the refusal"
    assert [d["address"] for d in call(platform, "GET", "platform/forwarding/declined")["declined"]] == ["late@outside.test"]
    assert "late@outside.test" in cli("forward-declined")
    call(platform, "DELETE", "platform/forwarding/declined/late@outside.test")
    call(platform, "DELETE", "platform/forwarding/declined/late@outside.test", status=404)
    assert "0 addresses" in cli("forward-declined")
    assert state("late@outside.test") == ("stopped", "blocked"), "asking again needs a new confirmation"
    call(a, "POST", f"admin/forwarding/{late_id}/again", {})
    assert state("late@outside.test") == ("asked", None)
    assert "Forwarding is on" in link(confirmation("late@outside.test", 1), "confirm")
    print("PASS a bounce pauses, the recipient stops or declines, and the operator can take a refusal back")

    # The owner hears of it by email.
    told = lambda: {m["mail"]["Subject"] for m in out(to="owner@own.test")}
    wanted = {f"Mail for {ALICE} will be forwarded", f"{ALICE} no longer keeps forwarded mail", f"Forwarding from {ALICE} is paused",
              f"Forwarding from {ALICE} was stopped", f"Forwarding from {ALICE} is waiting"}
    try:
        wait_for(lambda: wanted <= told(), 40)
    except TimeoutError:
        raise AssertionError(wanted - told())
    print("PASS the account's owner is told by email about new targets, copies not kept, pauses, stops and limits")

    # Hosted: addresses outside the account only where the operator allows them.
    server.stop()
    server.start(FAY_MODE="saas", FAY_SYSTEM_SEND_KEY=system)
    sql(f"UPDATE tenants SET forward_outside=NULL WHERE tenant_id='{one}'")
    assert call(a, "GET", path)["outside"] == {"available": False, "reason": "operator"}
    refused(a, "POST", path + "/targets", {"address": "hosted@outside.test"}, 403, "outside_forwarding_off")
    deliver(message("Hosted"))
    wait_for(lambda: sorted(job("Hosted").split(",")) == ["done:", "kept:operator"])
    call(platform, "PUT", switch, {"outside": True})
    call(a, "POST", path + "/targets", {"address": "hosted@outside.test"})
    assert "Forwarding is on" in link(confirmation("hosted@outside.test"), "confirm")
    print("PASS a hosted server forwards outside the account only when the operator allows it")


def call_after(server, key, path, **env):
    server.start(**env)
    return call(key, "GET", path)


def download_raw(key, subject):
    from inbox import download
    found = next(m for m in sync(key)["emails"] if m["subject"] == subject)
    return download(key, f"{found['id']}/raw")


def checks():
    laboratory()
    os.environ["FAY_RECOVERY_BYTES"] = "1024"
    os.environ["FAY_PUBLIC_URL"] = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}"
    cli("migrate")
    receiver = sp.Popen([BIN, "receive"])
    server = Server()
    server.worker = Worker()
    server.worker.start()
    try:
        server.start()
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
        exercise(server)
    except BaseException:
        sp.run(["./relay", "logs", "--tail", "60"])
        raise
    finally:
        relay("down", "-v")
        server.worker.kill()
        server.stop()
        receiver.terminate()
        receiver.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
