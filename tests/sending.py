"""Send API, worker, generated Maddy relays and provider callbacks. No live provider.

The relay joins an internal Docker network where a fake server answers to the
real provider hostnames, so the generated production configuration is tested.
"""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
import email
import email.policy
import hashlib
import hmac
import json
import os
from pathlib import Path
import shutil
import socketserver
import ssl
import subprocess as sp
import threading
import time
import urllib.error
import urllib.request

from foundation import BIN, ROOT, call, cli, prepare, run
from inbox import provision
from transport import ALICE, BOB, wait_for

LAB = Path("provider")
TOPIC = "arn:aws:sns:us-west-2:123456789012:mail"
SNS = "sns.us-west-2.amazonaws.com"
SES = "email-smtp.us-west-2.amazonaws.com"
USER = "reader@outside.test"


def request(path, body, headers, status):
    req = urllib.request.Request(
        f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/{path}", data=body, headers=headers)
    try:
        res = urllib.request.urlopen(req, timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    value = json.load(res)
    assert res.status == status, (path, res.status, status, value)
    return value


def submit(key, idem, status=202, error=None, **fields):
    body = {"to": [USER], "subject": "Hello", "text": "Body\n.dot\n", **fields}
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json"}
    if idem:
        headers["Idempotency-Key"] = idem
    value = request("send", json.dumps(body).encode(), headers, status)
    assert error is None or value["error"] == error, value
    return value.get("id")


def settled(key, job, status, seconds=30):
    def check():
        return call(key, "GET", "send/" + job)["status"] == status
    try:
        wait_for(check, seconds)
    except TimeoutError:
        raise AssertionError((status, call(key, "GET", "send/" + job)))
    return call(key, "GET", "send/" + job)


def waiting(key, job, error):
    def check():
        state = call(key, "GET", "send/" + job)
        return (state["status"], state["error"]) == ("queued", error)
    wait_for(check)


def fault(name=""):
    (LAB / "reached").unlink(missing_ok=True)
    (LAB / "next").write_text(name)
    (LAB / "next").rename(LAB / "fault")


def received(job):
    """Copies of this send that reached the provider."""
    found = [json.loads(p.read_text()) for p in sorted((LAB / "out").glob("*.json"))]
    return [m for m in found if f"<{job}@" in m["raw"]]


def relay(*args):
    sp.run(["./relay", *args], check=True, timeout=120)


def sql(statement):
    return sp.check_output([
        "docker", "exec", f"fayfoundation{os.getpid()}-db-1", "psql",
        "-U", "fay_owner", "-d", "faymail", "-v", "ON_ERROR_STOP=1", "-Atc", statement
    ], text=True).strip()


def openssl(*args, **kwargs):
    return sp.run(["openssl", *args], check=True, capture_output=True, **kwargs).stdout


def certificates():
    LAB.mkdir()
    (LAB / "out").mkdir()
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=Synthetic CA",
            "-keyout", LAB / "ca.key", "-out", LAB / "ca.pem")
    names = ",".join("DNS:" + h for h in ["smtp.resend.com", SES, SNS])
    (LAB / "ext").write_text("subjectAltName=" + names)
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=fixture",
            "-keyout", LAB / "server.key", "-out", LAB / "server.csr")
    openssl("x509", "-req", "-days", "2", "-in", LAB / "server.csr", "-CA", LAB / "ca.pem", "-CAkey", LAB / "ca.key",
            "-CAcreateserial", "-extfile", LAB / "ext", "-out", LAB / "server.pem")
    # Stands in for the certificate AWS publishes for SNS message signing.
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=sns.amazonaws.com",
            "-keyout", LAB / "sns.key", "-out", LAB / "sns.pem")


@contextmanager
def fake_sns():
    """HTTPS proxy that answers only for the SNS host. Everything else is refused."""
    tls = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
    tls.load_cert_chain(LAB / "server.pem", LAB / "server.key")
    cert, paths = (LAB / "sns.pem").read_bytes(), []

    class Proxy(socketserver.StreamRequestHandler):
        def handle(self):
            target = self.rfile.readline().split()[1].decode()
            while self.rfile.readline().strip():
                pass
            if target != SNS + ":443":
                self.wfile.write(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                return
            self.wfile.write(b"HTTP/1.1 200 OK\r\n\r\n")
            with tls.wrap_socket(self.request, server_side=True) as sock:
                stream = sock.makefile("rb")
                path = stream.readline().split()[1].decode()
                while stream.readline().strip():
                    pass
                paths.append(path)
                sock.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: %d\r\n\r\n" % len(cert) + cert)

    class Server(socketserver.ThreadingTCPServer):
        daemon_threads = True

    with Server(("127.0.0.1", 0), Proxy) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        yield f"http://127.0.0.1:{server.server_address[1]}", paths
        server.shutdown()


def now():
    return datetime.now(timezone.utc).isoformat()


def resend_event(tenant, secret, kind, job, to=USER, event_id=None, status=200, age=0, **data):
    body = json.dumps({"type": "email." + kind, "created_at": now(), "data": {
        "email_id": "provider-id", "message_id": f"<{job}@any.test>", "to": [to], **data}}).encode()
    msg, stamp = event_id or os.urandom(8).hex(), str(int(time.time()) - age)
    mac = hmac.new(base64.b64decode(secret.removeprefix("whsec_")), f"{msg}.{stamp}.".encode() + body, hashlib.sha256)
    headers = {"svix-id": msg, "svix-timestamp": stamp,
               "svix-signature": "v1," + base64.b64encode(mac.digest()).decode()}
    return request("callbacks/resend/" + tenant, body, headers, status)


def sns_event(tenant, message, kind="Notification", topic=TOPIC, status=200, tamper=False, **extra):
    value = {"Type": kind, "MessageId": os.urandom(8).hex(), "TopicArn": topic, "Timestamp": now(),
             "Message": message if isinstance(message, str) else json.dumps(message), **extra}
    signed = "".join(f"{k}\n{value[k]}\n" for k in sorted(value))
    signature = openssl("dgst", "-sha256", "-sign", LAB / "sns.key", input=signed.encode())
    value.update(SignatureVersion="2", Signature=base64.b64encode(signature).decode(),
                 SigningCertURL=f"https://{SNS}/SimpleNotificationService-0123.pem")
    if tamper:
        value["Message"] += " "
    return request("callbacks/ses/" + tenant, json.dumps(value).encode(), {"Content-Type": "text/plain"}, status)


def exercise(worker, sns_paths):
    a, mailbox, reader, alice = provision("one.test", ALICE)
    b, _, _, bob = provision("two.test", BOB)
    one, two = (call(k, "GET", "me")["tenant_id"] for k in (a, b))
    sibling = call(a, "POST", "admin/mailboxes", {"address": "orders@one.test"})["mailbox_id"]
    orders = call(a, "POST", "admin/keys", {"mailbox_id": sibling, "scope": "mail:send"})["token"]

    submit(alice, "x", 409, "relay_not_configured")
    submit(alice, None, 400, "idempotency_key_required")
    submit(reader, "x", 403)
    submit(a, "x", 403)
    for bad in [{"to": []}, {"to": ["a@b.test\r\nX: y"]}, {"to": [USER, USER.upper()]}, {"to": [USER] * 51},
                {"subject": "a\r\nBcc: x@y.test"}, {"subject": " "}, {"text": None}, {"from": BOB}]:
        submit(alice, "x", 400, "invalid_request", **bad)
    submit(alice, "x", 413, text="x" * (1024 * 1024 + 1))
    call(a, "PUT", "admin/relay", {"provider": "resend", "password": "{env:PATH}"}, 400)
    # Two tenants share a provider and must never share credentials.
    call(a, "PUT", "admin/relay", {"provider": "resend", "password": "key-one"})
    call(b, "PUT", "admin/relay", {"provider": "resend", "password": "key-two"})
    early = submit(alice, "early")
    waiting(alice, early, "relay_not_deployed")
    relay("up", "-d", "provider")
    relay("apply")
    config = Path(".local/relay/maddy.conf")
    assert config.stat().st_mode & 0o777 == 0o600
    result = settled(alice, early, "accepted")
    assert result["recipients"] == [{"address": USER, "delivery": None, "updated_at": None}], result
    [copy] = received(early)
    assert copy["login"] == ["resend", "key-one"] and copy["host"] == "smtp.resend.com", copy
    other = submit(bob, "early", subject="Grüße", html="<b>Olá</b>", to=["One@c.test", "two@c.test"])
    settled(bob, other, "accepted")
    [copy] = received(other)
    assert copy["login"] == ["resend", "key-two"] and copy["to"] == ["One@c.test", "two@c.test"], copy
    msg = email.message_from_string(copy["raw"], policy=email.policy.default)
    assert msg["From"] == BOB and msg["Subject"] == "Grüße" and msg["Resend-Idempotency-Key"] == other
    plain = msg.get_body(("plain",)).get_content()
    assert plain == "Body\r\n.dot\r\n", (plain, copy["raw"])
    assert msg.get_body(("html",)).get_content().strip() == "<b>Olá</b>"
    assert sql(f"SELECT count(*) FROM sends WHERE status='accepted' AND content IS NOT NULL") == "0"
    print("PASS validation, durable queueing, TLS relay and per-tenant credentials")

    assert submit(alice, "early") == early
    submit(alice, "early", 409, "idempotency_key_reused", subject="Different")
    with ThreadPoolExecutor(max_workers=8) as pool:
        ids = set(pool.map(lambda _: submit(alice, "race"), range(16)))
    assert len(ids) == 1, ids
    settled(alice, ids.pop(), "accepted")
    assert submit(orders, "early") != early
    for key, status in [(bob, 404), (orders, 404), (reader, 403), (a, 403)]:
        call(key, "GET", "send/" + early, status=status)
    print("PASS idempotent replay, payload conflict, concurrent duplicates and status isolation")

    fault("defer")
    job = submit(alice, "defer")
    wait_for(lambda: call(alice, "GET", "send/" + job)["attempts"] >= 2)
    waiting(alice, job, "provider_deferred")
    fault()
    settled(alice, job, "accepted")
    assert len(received(job)) == 1
    fault("defer")
    job = submit(alice, "expire")
    waiting(alice, job, "provider_deferred")
    sql(f"UPDATE sends SET expires_at=now() WHERE send_id='{job}'")
    assert settled(alice, job, "failed")["error"] == "provider_deferred"
    fault("reject")
    result = settled(alice, submit(alice, "reject"), "failed")
    assert (result["error"], result["smtp_code"]) == ("provider_rejected", 554), result
    fault("reject-rcpt")
    job = submit(alice, "rcpt", to=[USER, "bad@outside.test"])
    assert settled(alice, job, "failed")["smtp_code"] == 550
    assert received(job) == []
    fault("plaintext")
    job = submit(alice, "plaintext")
    waiting(alice, job, "relay_unavailable")
    assert received(job) == []
    fault()
    settled(alice, job, "accepted")
    fault("defer")
    job = submit(orders, "disabled")
    waiting(orders, job, "provider_deferred")
    call(a, "PUT", "admin/mailboxes/" + sibling, {"active": False})
    wait_for(lambda: sql(f"SELECT error FROM sends WHERE send_id='{job}'") == "mailbox_disabled")
    fault()
    print("PASS throttling, explicit rejection, STARTTLS enforcement and disabled mailbox")

    # The provider has the message but its response is lost.
    fault("drop")
    lost, seen = submit(alice, "lost"), submit(alice, "seen")
    for job in (lost, seen):
        assert settled(alice, job, "unknown")["error"] == "response_lost"
    fault()
    time.sleep(3)
    assert len(received(lost)) == len(received(seen)) == 1
    pending = {u["send_id"] for u in call(a, "GET", "admin")["unresolved_sends"]}
    assert pending == {lost, seen}, pending
    assert call(b, "GET", "admin")["unresolved_sends"] == []
    call(b, "POST", f"admin/sends/{lost}/resolve", {"action": "retry"}, 404)
    call(a, "POST", f"admin/sends/{lost}/resolve", {"action": "retry"})
    settled(alice, lost, "accepted")
    assert [m["raw"].count(f"Resend-Idempotency-Key: {lost}") for m in received(lost)] == [1, 1]
    call(a, "POST", f"admin/sends/{lost}/resolve", {"action": "retry"}, 409)
    print("PASS lost provider response stays unknown until an admin resolves it")

    for stage, expected in [("hang-rcpt", "accepted"), ("hang", "unknown")]:
        fault(stage)
        job = submit(alice, "crash-" + stage)
        wait_for(lambda: received(job) if stage == "hang" else (LAB / "reached").exists())
        worker.kill()
        assert call(alice, "GET", "send/" + job)["status"] == "submitting"
        fault()
        sql("UPDATE sends SET lease_expires_at=now() WHERE status='submitting'")
        worker.start()
        settled(alice, job, expected)
        assert len(received(job)) == 1
    crashed = job
    print("PASS worker crash before and after DATA")

    secrets = ["whsec_" + base64.b64encode(os.urandom(24)).decode() for _ in range(2)]
    call(a, "PUT", "admin/callbacks", {"provider": "resend", "signing_secret": "weak"}, 400)
    for key, secret in zip((a, b), secrets):
        call(key, "PUT", "admin/callbacks", {"provider": "resend", "signing_secret": secret})
    assert secrets[0] not in json.dumps(call(a, "GET", "admin"))
    resend_event(one, secrets[1], "delivered", seen, status=401)
    resend_event(one, secrets[0], "delivered", seen, status=401, age=600)
    # A valid event from another tenant cannot touch this send.
    assert not resend_event(two, secrets[1], "delivered", seen)["matched"]
    assert call(alice, "GET", "send/" + seen)["status"] == "unknown"
    assert resend_event(one, secrets[0], "delivered", seen)["matched"]
    result = call(alice, "GET", "send/" + seen)
    assert result["status"] == "accepted" and result["recipients"][0]["delivery"] == "delivered", result
    bounce = {"event_id": "msg_fixed", "bounce": {"type": "Permanent"}}
    resend_event(one, secrets[0], "bounced", early, **bounce)
    resend_event(one, secrets[0], "bounced", early, **bounce)
    assert sql("SELECT count(*) FROM send_events WHERE event_id='msg_fixed'") == "1"
    assert call(alice, "GET", "send/" + early)["recipients"][0]["delivery"] == "bounced"
    submit(alice, "blocked", 422, "recipient_suppressed", to=[USER.upper()])
    settled(bob, submit(bob, "not-blocked"), "accepted")
    call(b, "DELETE", "admin/suppressions/" + USER, status=404)
    call(a, "DELETE", "admin/suppressions/" + USER)
    resend_event(one, secrets[0], "bounced", early, bounce={"type": "Temporary"})
    assert call(a, "GET", "admin")["suppressions"] == []
    print("PASS Resend signatures, tenant-safe correlation, replay and suppression")

    # Switch tenant one to SES while tenant two has a submission in flight.
    relay_settings = {"provider": "ses", "region": "us-west-2", "username": "AKIASYNTHETIC", "password": "ses/pass+1="}
    call(a, "PUT", "admin/relay", relay_settings)
    moved = submit(alice, "moved")
    waiting(alice, moved, "relay_not_deployed")
    fault("hang")
    flight = submit(bob, "flight")
    wait_for(lambda: received(flight))
    fault()
    relay("apply")
    settled(bob, flight, "accepted")
    settled(alice, moved, "accepted")
    [copy] = received(moved)
    assert (copy["host"], copy["login"]) == (SES, ["AKIASYNTHETIC", "ses/pass+1="]), copy
    assert f"X-SES-MESSAGE-TAGS: faymail={moved}" in copy["raw"]
    settled(bob, submit(bob, "after-restart"), "accepted")
    wait_for(lambda: len(list(Path(".local/relay/sockets").glob("*.sock"))) == 2)
    assert "key-one" not in config.read_text()
    call(b, "PUT", "admin/relay", {"provider": "resend", "password": "revoked"})
    relay("apply")
    denied = submit(bob, "denied")
    waiting(bob, denied, "relay_authentication_failed")
    call(b, "PUT", "admin/relay", {"provider": "resend", "password": "key-two"})
    relay("apply")
    settled(bob, denied, "accepted")
    print("PASS live credential changes, in-flight submission and authentication recovery")

    call(a, "PUT", "admin/callbacks", {"provider": "ses", "topic_arn": "arn:aws:sns:us-west-2:1:x"}, 400)
    call(a, "PUT", "admin/callbacks", {"provider": "ses", "topic_arn": TOPIC})
    subscribe = {"kind": "SubscriptionConfirmation", "Token": "t"}
    url = f"https://{SNS}/?Action=ConfirmSubscription&Token=t"
    sns_event(one, "confirm", SubscribeURL="https://evil.test/", status=401, **subscribe)
    assert sns_event(one, "confirm", SubscribeURL=url, **subscribe)["confirmed"]
    assert sns_paths[-1] == "/?Action=ConfirmSubscription&Token=t", sns_paths
    mail = {"timestamp": now(), "destination": [USER], "tags": {"faymail": [moved]}}
    delivery = {"eventType": "Delivery", "mail": mail, "delivery": {"timestamp": now(), "recipients": [USER]}}
    sns_event(one, delivery, tamper=True, status=401)
    sns_event(one, delivery, topic=TOPIC + "-other", status=401)
    sns_event(two, delivery, status=404)
    assert sns_event(one, delivery)["matched"]
    assert call(alice, "GET", "send/" + moved)["recipients"][0]["delivery"] == "delivered"
    headers = [{"name": "Message-ID", "value": f"<{crashed}@one.test>"}]
    complaint = {"notificationType": "Complaint", "mail": {"timestamp": now(), "headers": headers},
                 "complaint": {"timestamp": now(), "complainedRecipients": [{"emailAddress": USER}]}}
    assert sns_event(one, complaint)["matched"]
    assert call(alice, "GET", "send/" + crashed)["status"] == "accepted"
    assert call(a, "GET", "admin")["suppressions"][0]["reason"] == "complained"
    print("PASS SNS signatures, pinned topic, subscription confirmation and SES events")

    spent = call(b, "GET", "admin")["tenant"]["sent_recipients"]
    call(b, "PUT", "admin/sending", {"daily_recipients": spent + 1})
    submit(bob, "limit", 429, "daily_recipient_limit", to=["a@c.test", "b@c.test"])
    with ThreadPoolExecutor(max_workers=2) as pool:
        def attempt(n):
            try:
                return submit(bob, f"limit-{n}", to=["a@c.test"])
            except AssertionError:
                return submit(bob, f"limit-{n}", 429, to=["a@c.test"])
        ids = [x for x in pool.map(attempt, range(2)) if x]
    assert len(ids) == 1
    assert submit(bob, "early", subject="Grüße", html="<b>Olá</b>", to=["One@c.test", "two@c.test"]) == other
    sql("UPDATE tenants SET sent_on=sent_on-1")
    settled(bob, submit(bob, "tomorrow", to=["a@c.test"]), "accepted")
    print("PASS daily recipient limit under concurrent requests and reset")


class Worker:
    def start(self):
        self.proc = sp.Popen([BIN, "send-worker"])

    def kill(self):
        self.proc.kill()
        self.proc.wait()


def checks():
    for item in ["relay", "compose.relay.yaml"]:
        shutil.copy(ROOT / item, item)
    certificates()
    shutil.copy(ROOT / "tests/provider.py", LAB)
    accounts = [["smtp.resend.com", "resend", "key-one"], ["smtp.resend.com", "resend", "key-two"],
                [SES, "AKIASYNTHETIC", "ses/pass+1="]]
    (LAB / "accounts.json").write_text(json.dumps(accounts))
    fault()
    Path("override.json").write_text(json.dumps({
        "services": {
            "relay": {"environment": {"SSL_CERT_FILE": "/ca.pem"}, "volumes": ["./provider/ca.pem:/ca.pem:ro"]},
            "provider": {
                "image": "python:3.12-slim-bookworm", "user": f"{os.getuid()}:{os.getgid()}", "init": True,
                "command": ["python", "-u", "/lab/provider.py"], "volumes": ["./provider:/lab"],
                "networks": {"default": {"aliases": ["smtp.resend.com", SES]}}}},
        "networks": {"default": {"internal": True}}}))
    os.environ.update(FAY_RELAY_OVERRIDE="override.json", FAY_RELAY_PROJECT=f"fayrelay{os.getpid()}",
                      FAY_BIN=str(BIN), FAY_SEND_RETRY_SECONDS="0.5")
    cli("migrate")
    worker = Worker()
    with fake_sns() as (proxy, paths):
        env = dict(os.environ, HTTPS_PROXY=proxy, SSL_CERT_FILE=str((LAB / "ca.pem").resolve()))
        api = sp.Popen([BIN, "api"], env=env)
        worker.start()
        try:
            def up():
                try:
                    call("bad", "GET", "me", status=401)
                    return True
                except urllib.error.URLError:
                    return False
            wait_for(up)
            exercise(worker, paths)
        except BaseException:
            sp.run(["./relay", "logs", "--tail", "60"])
            raise
        finally:
            relay("down")
            worker.kill()
            api.terminate()
            api.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
