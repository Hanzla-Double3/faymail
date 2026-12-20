"""Webhook and Web Push delivery against a local HTTPS receiver. No live push service."""
import base64
from contextlib import contextmanager
import hashlib
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import ssl
import subprocess as sp
import threading
import time
import urllib.error

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, utils
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

from foundation import BIN, call, cli, prepare, run
from inbox import deliver, provision, sync
from sending import openssl, sql
from transport import ALICE, BOB, wait_for


def b64(data):
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


def unb64(text):
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


class Receiver:
    """Records requests. Each path can be given a queue of faults before 204."""

    def __init__(self):
        self.seen, self.faults = [], {}

    def at(self, path):
        return [r for r in self.seen if r["path"] == path]

    @contextmanager
    def serve(self):
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=Synthetic CA",
                "-keyout", "ca.key", "-out", "ca.pem")
        Path("ext").write_text("subjectAltName=DNS:localhost")
        openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", "tls.key", "-out", "tls.csr")
        openssl("x509", "-req", "-days", "2", "-in", "tls.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-extfile", "ext", "-out", "tls.pem")
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                body = self.rfile.read(int(self.headers["Content-Length"]))
                faults = outer.faults.get(self.path, [])
                fault = faults.pop(0) if faults else 204
                outer.seen.append({"path": self.path, "headers": self.headers, "body": body, "at": time.time()})
                if fault == "hang":
                    time.sleep(8)
                if fault in ("hang", "drop"):
                    self.close_connection = True
                    return
                self.send_response(fault)
                if fault == 302:
                    self.send_header("Location", "/redirected")
                if fault == 429:
                    self.send_header("Retry-After", "3")
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.daemon_threads = True
        tls = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        tls.load_cert_chain("tls.pem", "tls.key")
        server.socket = tls.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.url = f"https://localhost:{server.server_address[1]}"
        yield self
        server.shutdown()


class Device:
    """A browser subscription that can decrypt what it receives."""

    def __init__(self, receiver, name):
        self.path, self.receiver = "/push/" + name, receiver
        self.key, self.auth = ec.generate_private_key(ec.SECP256R1()), os.urandom(16)
        self.public = self.key.public_key().public_bytes(
            serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)

    def json(self):
        return {"endpoint": self.receiver.url + self.path, "expirationTime": None,
                "keys": {"p256dh": b64(self.public), "auth": b64(self.auth)}}

    def open(self, request, vapid_key):
        headers, body = request["headers"], request["body"]
        assert headers["Content-Encoding"] == "aes128gcm" and int(headers["TTL"]) > 0
        token, key = headers["Authorization"].removeprefix("vapid t=").split(", k=")
        assert key == vapid_key
        signed, signature = token.rsplit(".", 1)
        raw = unb64(signature)
        der = utils.encode_dss_signature(int.from_bytes(raw[:32]), int.from_bytes(raw[32:]))
        ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256R1(), unb64(key)).verify(
            der, signed.encode(), ec.ECDSA(hashes.SHA256()))
        claims = json.loads(unb64(signed.split(".")[1]))
        assert claims["aud"] == self.receiver.url and claims["sub"] == "mailto:ops@faymail.test"
        assert time.time() < claims["exp"] <= time.time() + 86400

        salt, sender, sealed = body[:16], body[21:86], body[86:]
        assert body[20] == 65 and int.from_bytes(body[16:20]) >= len(sealed)

        def derive(salt, secret, info, size):
            return HKDF(hashes.SHA256(), size, salt, info).derive(secret)
        shared = self.key.exchange(ec.ECDH(), ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256R1(), sender))
        secret = derive(self.auth, shared, b"WebPush: info\0" + self.public + sender, 32)
        plain = AESGCM(derive(salt, secret, b"Content-Encoding: aes128gcm\0", 16)).decrypt(
            derive(salt, secret, b"Content-Encoding: nonce\0", 12), sealed, None)
        assert plain[-1:] == b"\2"
        return json.loads(plain[:-1])


def signed(request, secret):
    stamp = request["headers"]["FayMail-Timestamp"]
    assert abs(time.time() - int(stamp)) < 60
    mac = hmac.new(secret.encode(), stamp.encode() + b"." + request["body"], hashlib.sha256).hexdigest()
    return hmac.compare_digest(request["headers"]["FayMail-Signature"], "v1=" + mac)


class Worker:
    def start(self):
        self.proc = sp.Popen([BIN, "notify-worker"])

    def kill(self):
        self.proc.kill()
        self.proc.wait()


def exercise(worker, hooks):
    a, box, reader, sender = provision("one.test", ALICE)
    b, other, *_ = provision("two.test", BOB)
    count = iter(range(1, 1000))

    def mail(to=ALICE):
        n = next(count)
        deliver(f"From: x@outside.test\r\nSubject: private subject {n}\r\n\r\nprivate body\r\n".encode(), to)

    def configure(key=a, mailbox=box, status=200, **body):
        return call(key, "PUT", f"admin/mailboxes/{mailbox}/notifications", body, status)

    def jobs(status="", key=a):
        return call(key, "GET", "admin/notifications" + (status and "?status=" + status))["notifications"]

    def latest(status, error=None):
        def check():
            job = jobs()[0]
            return job if (job["status"], job["error"]) == (status, error) else None
        wait_for(check)
        return check()

    mail()
    assert jobs() == []
    for url in ["http://hooks.example.com/", "https://127.0.0.1/", "https://169.254.169.254/latest", "https://[::1]/",
                "https://localhost/", "https://u:p@hooks.example.com/", "https://hooks.example.com:8443/", "nonsense"]:
        assert configure(mode="webhook", url=url, status=400)["error"] == "webhook_url_not_allowed"
    try:
        configure(mode="sometimes", status=422)
    except json.JSONDecodeError:
        pass  # The status matched. Axum describes malformed JSON in plain text.
    configure(key=b, mode="off", status=404)
    configure(key=reader, mode="off", status=403)
    # The name passes validation and resolves to loopback. It must not be contacted.
    configure(mode="webhook", url="https://hooks.localhost/")
    mail()
    latest("queued", "connection_failed")
    configure(mode="off")
    assert latest("cancelled", "destination_revoked")
    assert hooks.seen == []
    print("PASS polling mode, unsafe webhook URLs and private address checks")

    secret = configure(mode="webhook", url=hooks.url + "/a")["signing_secret"]
    assert configure(mode="webhook", url=hooks.url + "/a")["signing_secret"] is None
    assert secret not in json.dumps(call(a, "GET", "admin"))
    mail()
    job = latest("delivered")
    request = hooks.at("/a")[0]
    event = json.loads(request["body"])
    assert signed(request, secret) and not signed(request, secret + "0")
    assert event == {"event_id": job["event_id"], "type": "mail.received", "mailbox_id": box, "email_id": "3"}
    assert [m["id"] for m in sync(reader, "0")["emails"]] == ["1", "2", "3"]
    mail(BOB)
    assert jobs(key=b) == []
    print("PASS signed webhook with identifiers only, and catch-up through sync")

    hooks.faults["/a"] = [500, "drop", 302, 404]
    mail()
    wait_for(lambda: len(hooks.at("/a")) == 6)
    assert latest("delivered")["attempts"] == 5
    repeats = [json.loads(r["body"]) for r in hooks.at("/a")[1:]]
    assert all(r == repeats[0] for r in repeats) and not hooks.at("/redirected")
    assert all(signed(r, secret) for r in hooks.at("/a"))
    hooks.faults["/a"] = [429]
    mail()
    wait_for(lambda: len(hooks.at("/a")) == 8)
    first, second = hooks.at("/a")[-2:]
    assert second["at"] - first["at"] >= 2.9
    hooks.faults["/a"] = ["hang"]
    mail()
    wait_for(lambda: len(hooks.at("/a")) == 9)
    worker.kill()
    assert jobs()[0]["status"] == "sending"
    sql("UPDATE notification_jobs SET lease_expires_at=now() WHERE status='sending'")
    worker.start()
    latest("delivered")
    assert hooks.at("/a")[-1]["body"] == hooks.at("/a")[-2]["body"]
    print("PASS retries, Retry-After, refused redirects, lost responses and worker crash")

    hooks.faults["/a"] = [500] * 100
    mail()
    failing = latest("queued", "destination_unavailable")["id"]
    sql(f"UPDATE notification_jobs SET expires_at=now() WHERE job_id='{failing}'")
    latest("exhausted", "destination_unavailable")
    assert [j["id"] for j in jobs("exhausted")] == [failing]
    assert call(a, "GET", "admin")["notifications"]["exhausted"] == 1
    call(b, "POST", f"admin/notifications/{failing}/replay", status=404)
    hooks.faults["/a"] = []
    call(a, "POST", f"admin/notifications/{failing}/replay")
    latest("delivered")
    call(a, "POST", f"admin/notifications/{failing}/replay", status=409)
    hooks.faults["/a"] = [500] * 100
    mail()
    stale = latest("queued", "destination_unavailable")["id"]
    renewed = configure(mode="webhook", url=hooks.url + "/b")["signing_secret"]
    assert renewed and renewed != secret
    wait_for(lambda: jobs()[0]["status"] == "cancelled")
    before = len(hooks.at("/a"))
    call(a, "POST", f"admin/notifications/{stale}/replay")
    latest("delivered")
    assert signed(hooks.at("/b")[0], renewed) and not signed(hooks.at("/b")[0], secret)
    assert len(hooks.at("/a")) == before
    rotated = configure(mode="webhook", url=hooks.url + "/b", rotate_secret=True)["signing_secret"]
    mail()
    latest("delivered")
    assert signed(hooks.at("/b")[-1], rotated)
    print("PASS exhausted jobs, replay, endpoint change and secret rotation")

    def issue(push=True):
        return call(a, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read", "push_register": push})
    first, second = issue(), issue()
    one, two = first["token"], second["token"]
    phone, laptop = Device(hooks, "phone"), Device(hooks, "laptop")
    for key in (reader, sender, a):
        call(key, "POST", "push/subscriptions", phone.json(), 403)
    vapid = call(one, "GET", "push/key")["public_key"]
    for change in [{"endpoint": "https://10.0.0.1/x"}, {"keys": {"p256dh": b64(b"\4" + bytes(64)), "auth": b64(bytes(16))}},
                   {"keys": {"p256dh": b64(phone.public), "auth": b64(bytes(15))}}]:
        call(one, "POST", "push/subscriptions", {**phone.json(), **change}, 400)
    registered = call(one, "POST", "push/subscriptions", phone.json())
    assert registered["mode"] == "webhook"
    assert call(one, "POST", "push/subscriptions", phone.json()) == registered
    removable = call(two, "POST", "push/subscriptions", laptop.json())["subscription_id"]
    configure(mode="push")
    mail()
    wait_for(lambda: hooks.at(phone.path) and hooks.at(laptop.path))
    events = [d.open(hooks.at(d.path)[0], vapid) for d in (phone, laptop)]
    assert events[0] == events[1] and set(events[0]) == {"event_id", "type", "mailbox_id", "email_id"}
    assert len(call(a, "GET", "admin")["subscriptions"]) == 2
    print("PASS encrypted Web Push fan-out, VAPID and registration checks")

    hooks.faults[phone.path] = [503, 410]
    mail()
    wait_for(lambda: len(call(a, "GET", "admin")["subscriptions"]) == 1)
    assert len(hooks.at(phone.path)) == 3
    gone = next(j for j in jobs("cancelled") if j["error"] == "subscription_expired")["id"]
    assert call(a, "POST", f"admin/notifications/{gone}/replay", status=409)["error"] == "destination_revoked"
    call(one, "POST", "push/subscriptions", phone.json())
    call(one, "DELETE", "push/subscriptions/" + removable, status=404)
    hooks.faults[laptop.path] = [503] * 100
    mail()
    wait_for(lambda: len(hooks.at(laptop.path)) >= 3)
    call(two, "DELETE", "push/subscriptions/" + removable)
    wait_for(lambda: not jobs("queued") and not jobs("sending"))
    hooks.faults[phone.path] = [503] * 100
    mail()
    wait_for(lambda: jobs("queued"))
    call(a, "DELETE", "admin/keys/" + first["key_id"])
    wait_for(lambda: not jobs("queued") and not jobs("sending"))
    seen = len(hooks.seen)
    mail()
    assert jobs("queued") == [] and len(hooks.seen) == seen
    print("PASS expired subscriptions, device removal and key revocation")

    newest = call(reader, "GET", "mail")
    ids = [int(m["id"]) for m in newest["emails"]]
    assert ids == sorted(ids, reverse=True) and not newest["has_more"]
    assert [m["id"] for m in call(reader, "GET", "mail?before=3")["emails"]] == ["2", "1"]
    call(sender, "GET", "mail", status=403)
    assert call(sender, "GET", "send") == {"sends": [], "has_more": False}
    call(reader, "GET", "send", status=403)
    call(a, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})
    for n in range(53):
        sql(f"INSERT INTO sends(tenant_id,mailbox_id,key_id,idempotency_key,request_digest,recipients,content) SELECT "
            f"tenant_id,mailbox_id,key_id,'k{n}',sha256('x'),ARRAY['x@y.test'],'{{\"subject\":\"s{n}\"}}' "
            f"FROM api_keys WHERE mailbox_id='{box}' AND scope='mail:send'") if n % 10 == 0 or n > 49 else None
    page = call(sender, "GET", "send")
    assert page["sends"][0]["subject"] == "s52"
    older = call(sender, "GET", "send?before=" + page["sends"][0]["id"])["sends"]
    assert older == page["sends"][1:]
    print("PASS newest-first mail and send history")
    send_changes(a, b, box, sender, hooks, configure, jobs)


def send_changes(a, b, box, sender, hooks, configure, jobs):
    """Runs without a send worker, so each change is made here as the worker or a callback would."""
    def make(key, status="queued"):
        sql(f"INSERT INTO sends(tenant_id,mailbox_id,key_id,idempotency_key,request_digest,recipients,content) SELECT "
            f"tenant_id,mailbox_id,key_id,'{key}',sha256('x'),ARRAY['x@y.test','z@y.test'],'{{\"subject\":\"secret\"}}' "
            f"FROM api_keys WHERE mailbox_id='{box}' AND scope='mail:send'")
        job = sql(f"SELECT send_id FROM sends WHERE idempotency_key='{key}'")
        if status != "queued":
            change(job, status)
        return job

    def change(job, status):
        sql(f"UPDATE sends SET status='{status}',content=CASE WHEN '{status}' IN ('accepted','failed') THEN NULL "
            f"ELSE content END WHERE send_id='{job}'")

    def about(job, key=a):
        return [j for j in jobs(key=key) if j["send_id"] == job]
    reply = configure(mode="webhook", url=hooks.url + "/s")
    assert reply["send_events"] is False
    assert about(make("silent", "accepted")) == []
    assert configure(mode="webhook", url=hooks.url + "/s", send_events=True)["send_events"] is True
    assert configure(mode="webhook", url=hooks.url + "/s")["send_events"] is True
    job = make("loud")
    assert about(job) == []
    change(job, "unknown")
    wait_for(lambda: len(hooks.at("/s")) == 1)
    [request] = hooks.at("/s")
    event = json.loads(request["body"])
    assert signed(request, reply["signing_secret"])
    assert event == {"event_id": about(job)[0]["event_id"], "type": "send.status", "mailbox_id": box, "send_id": job}
    sql("INSERT INTO send_events(tenant_id,provider,event_id,recipient,send_id,kind,occurred_at) "
        f"SELECT tenant_id,'ses','e1',r,send_id,'delivered',now() FROM sends,unnest(recipients) r WHERE send_id='{job}'")
    wait_for(lambda: len(hooks.at("/s")) == 2)
    assert len(about(job)) == 2 and about(job, b) == [] and about(job)[0]["email_id"] is None
    # An admin's retry is not an outcome. Switching the option off stops what is waiting.
    change(job, "queued")
    assert len(about(job)) == 2
    hooks.faults["/s"] = [500] * 100
    change(job, "failed")
    wait_for(lambda: about(job)[0]["error"] == "destination_unavailable")
    configure(mode="webhook", url=hooks.url + "/s", send_events=False)
    wait_for(lambda: about(job)[0]["status"] == "cancelled")
    assert about(make("silent-again", "failed")) == []
    # Retention removes the notifications together with the send.
    sql(f"UPDATE sends SET updated_at=now()-interval '91 days' WHERE send_id='{job}'")
    cli("cleanup")
    assert about(job) == []
    print("PASS opt-in send webhooks with identifiers only, cancellation and retention")


def checks():
    hooks, worker = Receiver(), Worker()
    cli("migrate")
    with hooks.serve():
        os.environ.update(FAY_NOTIFY_RETRY_SECONDS="0.2", SSL_CERT_FILE=str(Path("ca.pem").resolve()),
                          FAY_NOTIFY_PRIVATE_HOSTS=hooks.url.removeprefix("https://"),
                          FAY_VAPID_SUBJECT="mailto:ops@faymail.test")
        procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"])]
        worker.start()
        try:
            def up():
                try:
                    call("bad", "GET", "me", status=401)
                    return Path(".local/sockets/inbox.sock").exists()
                except urllib.error.URLError:
                    return False
            wait_for(up)
            exercise(worker, hooks)
        finally:
            worker.kill()
            for proc in procs:
                proc.terminate()
                proc.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
