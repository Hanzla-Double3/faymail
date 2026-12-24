"""Send API, worker, generated Maddy relays and provider callbacks. No live provider.

The relay joins an internal Docker network where a fake server answers to the
real provider hostnames, so the generated production configuration is tested.
"""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
import email
import email.policy
import hashlib
import hmac
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import socketserver
import ssl
import subprocess as sp
import threading
import time
import urllib.error
import urllib.parse
import uuid
import urllib.request

from foundation import BIN, ROOT, call, cli, prepare, run, zone
from inbox import download, provision, sync
from transport import ALICE, BOB, wait_for

LAB = Path("provider")
TOPIC = "arn:aws:sns:us-west-2:123456789012:mail"
SNS = "sns.us-west-2.amazonaws.com"
SES = "email-smtp.us-west-2.amazonaws.com"
USER = "reader@outside.test"
PLATFORM_TOPIC = "arn:aws:sns:us-west-2:123456789012:platform"
PLATFORM_SET = "faymail-platform"
ACCOUNT = "123456789012"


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


@contextmanager
def fake_ses():
    """The SES v2 API calls FayMail makes for platform sending, kept in memory."""
    state = {"tenants": {}, "identities": {}, "status": {}, "links": [], "calls": [], "auth": set()}
    lock = threading.Lock()

    class Api(socketserver.StreamRequestHandler):
        def answer(self, code, body=None, kind=None):
            data = json.dumps(body if body is not None else {}).encode()
            head = f"HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {len(data)}\r\n"
            if kind:
                head += f"x-amzn-ErrorType: {kind}:http://internal.amazon.com/\r\n"
            self.wfile.write(head.encode() + b"Connection: close\r\n\r\n" + data)

        def handle(self):
            method, path, _ = self.rfile.readline().decode().split(" ", 2)
            headers = {}
            while (line := self.rfile.readline().decode().strip()):
                name, value = line.split(":", 1)
                headers[name.lower()] = value.strip()
            raw = self.rfile.read(int(headers.get("content-length", 0)))
            body = json.loads(raw) if raw else {}
            with lock:
                state["calls"].append((method, path))
                state["auth"].add(headers["authorization"].split("/")[0])
                self.route(method, urllib.parse.unquote(path), body)

        def route(self, method, path, body):
            tenants, identities = state["tenants"], state["identities"]
            if (method, path) == ("POST", "/v2/email/tenants"):
                name = body["TenantName"]
                if name in tenants:
                    return self.answer(400, kind="AlreadyExistsException")
                assert body["SuppressionAttributes"]["SuppressionScope"] == "TENANT", body
                tenants[name] = f"arn:aws:ses:us-west-2:{ACCOUNT}:tenant/{name}/tn-{os.urandom(4).hex()}"
                return self.answer(200, {"TenantArn": tenants[name]})
            if (method, path) == ("POST", "/v2/email/tenants/get"):
                return self.answer(200, {"Tenant": {"TenantArn": tenants[body["TenantName"]]}})
            if (method, path) == ("POST", "/v2/email/tenants/delete"):
                if not tenants.pop(body["TenantName"], None):
                    return self.answer(404, kind="NotFoundException")
                return self.answer(200)
            if (method, path) == ("POST", "/v2/email/tenants/resources"):
                state["links"].append((body["TenantName"], body["ResourceArn"]))
                return self.answer(200)
            if (method, path) == ("POST", "/v2/email/identities"):
                domain = body["EmailIdentity"]
                if domain in identities:
                    return self.answer(400, kind="AlreadyExistsException")
                identities[domain] = {"set": body["ConfigurationSetName"], "tags": body["Tags"], "verified": False,
                                      "tokens": [f"{domain.split('.')[0]}{n}" for n in range(3)]}
                return self.answer(200, self.identity(domain))
            if path.startswith("/v2/email/identities/"):
                domain = path.rsplit("/", 1)[1]
                if domain not in identities:
                    return self.answer(404, kind="NotFoundException")
                if method == "DELETE":
                    del identities[domain]
                    return self.answer(200)
                return self.answer(200, self.identity(domain))
            if path.startswith("/v2/email/reputation/entities/RESOURCE/"):
                arn = path.removeprefix("/v2/email/reputation/entities/RESOURCE/")
                status = state["status"].get(arn, "ENABLED")
                managed = {"Status": status, "Cause": "Bounce rate above the limit"} if status == "DISABLED" else {"Status": "ENABLED"}
                return self.answer(200, {"ReputationEntity": {"SendingStatusAggregate": status, "AwsSesManagedStatus": managed}})
            self.answer(404, kind="UnknownOperationException")

        def identity(self, domain):
            found = state["identities"][domain]
            return {"VerifiedForSendingStatus": found["verified"], "Tags": found["tags"],
                    "DkimAttributes": {"Tokens": found["tokens"], "Status": "SUCCESS" if found["verified"] else "PENDING"}}

    class Server(socketserver.ThreadingTCPServer):
        daemon_threads = True

    with Server(("127.0.0.1", 0), Api) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        yield f"http://127.0.0.1:{server.server_address[1]}", state, lock
        server.shutdown()


@contextmanager
def fake_resend():
    """The Resend Domains API calls FayMail makes for platform sending, kept in memory."""
    state = {"domains": {}, "calls": [], "auth": set(), "agents": set(), "refuse": set(), "throttle": 0, "throttled": 0}
    lock = threading.Lock()

    def records(name, region):
        return [{"record": "DKIM", "name": "resend._domainkey", "type": "TXT", "ttl": "Auto", "status": "not_started",
                 "value": "p=" + name.split(".")[0].upper()},
                {"record": "SPF", "name": "send", "type": "MX", "ttl": "Auto", "status": "not_started",
                 "value": f"feedback-smtp.{region}.amazonses.com", "priority": 10},
                {"record": "SPF", "name": "send", "type": "TXT", "ttl": "Auto", "status": "not_started",
                 "value": "v=spf1 include:amazonses.com ~all"}]

    class Api(socketserver.StreamRequestHandler):
        def answer(self, code, body=None, extra=""):
            data = json.dumps(body if body is not None else {}).encode()
            head = f"HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {len(data)}\r\n{extra}"
            self.wfile.write(head.encode() + b"Connection: close\r\n\r\n" + data)

        def handle(self):
            method, path, _ = self.rfile.readline().decode().split(" ", 2)
            headers = {}
            while (line := self.rfile.readline().decode().strip()):
                name, value = line.split(":", 1)
                headers[name.lower()] = value.strip()
            raw = self.rfile.read(int(headers.get("content-length", 0)))
            body = json.loads(raw) if raw else {}
            with lock:
                state["calls"].append((method, path))
                state["auth"].add(headers.get("authorization"))
                state["agents"].add(headers.get("user-agent", "").split("/")[0])
                self.route(method, path, body)

        def route(self, method, path, body):
            domains = state["domains"]
            if state["throttle"]:
                state["throttle"] -= 1
                state["throttled"] += 1
                return self.answer(429, {"name": "rate_limit_exceeded", "message": "Too many requests."}, "retry-after: 1\r\n")
            if (method, path) == ("POST", "/domains"):
                name = body["name"]
                assert body["region"] == "eu-west-1" and body["open_tracking"] is False, body
                if name in state["refuse"]:
                    return self.answer(403, {"name": "validation_error", "message": "You have reached the domains included in your plan."})
                if any(d["name"] == name for d in domains.values()):
                    return self.answer(403, {"name": "validation_error", "message": f"The `{name}` domain has been registered already."})
                found = {"id": str(uuid.uuid4()), "name": name, "status": "not_started", "records": records(name, body["region"])}
                domains[found["id"]] = found
                return self.answer(201, found)
            if (method, path) == ("GET", "/domains"):
                return self.answer(200, {"data": [{"id": d["id"], "name": d["name"]} for d in domains.values()]})
            parts = path.strip("/").split("/")
            if parts[0] == "domains" and len(parts) >= 2:
                found = domains.get(parts[1])
                if not found:
                    return self.answer(404, {"name": "not_found", "message": "Domain not found"})
                if method == "DELETE":
                    del domains[parts[1]]
                    return self.answer(200, {"object": "domain", "id": parts[1], "deleted": True})
                if method == "POST" and parts[2:] == ["verify"]:
                    if found["status"] != "verified":
                        found["status"] = "pending"
                    return self.answer(200, {"object": "domain", "id": parts[1]})
                return self.answer(200, found)
            self.answer(404, {"name": "not_found", "message": "The requested endpoint does not exist."})

    class Server(socketserver.ThreadingTCPServer):
        daemon_threads = True

    with Server(("127.0.0.1", 0), Api) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        yield f"http://127.0.0.1:{server.server_address[1]}", state, lock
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


def sns_event(tenant, message, kind="Notification", topic=TOPIC, status=200, tamper=False, path=None, **extra):
    value = {"Type": kind, "MessageId": os.urandom(8).hex(), "TopicArn": topic, "Timestamp": now(),
             "Message": message if isinstance(message, str) else json.dumps(message), **extra}
    signed = "".join(f"{k}\n{value[k]}\n" for k in sorted(value))
    signature = openssl("dgst", "-sha256", "-sign", LAB / "sns.key", input=signed.encode())
    value.update(SignatureVersion="2", Signature=base64.b64encode(signature).decode(),
                 SigningCertURL=f"https://{SNS}/SimpleNotificationService-0123.pem")
    if tamper:
        value["Message"] += " "
    return request(path or "callbacks/ses/" + tenant, json.dumps(value).encode(), {"Content-Type": "text/plain"}, status)


def b64(data):
    return base64.b64encode(data).decode()


def attempt_large(key):
    """A request without a length counts as large: 400 with a free upload slot, 429 without."""
    conn = http.client.HTTPConnection("127.0.0.1", int(os.environ["FAY_API_PORT"]), timeout=10)
    conn.request("POST", "/v1/send", iter([b"{}"]), {"Authorization": "Bearer " + key, "Idempotency-Key": "large",
                                                    "Content-Type": "application/json"}, encode_chunked=True)
    res = conn.getresponse()
    return res.status, json.load(res)["error"]


def attachments(admin, alice, bob):
    csv, every = b"a;b\n.\r\nc\n" * 40, bytes(range(256))
    files = [{"name": "Jahresabschluß 2024.csv", "content_type": "text/csv", "content": b64(csv)},
             {"name": "all.bin", "content": b64(every)}]
    fields = {"to": [USER], "cc": ["Copy@C.test", "more@c.test"], "reply_to": "Help@One.Test", "attachments": files}
    bad_file = [{"name": "../x"}, {"name": ""}, {"content": ""}, {"content": "!!!!"}, {"content_type": "message/rfc822"},
                {"content_type": "text/plain\r\nX: y"}, {"path": "/etc/passwd"}]
    for bad in [{"to": []}, {"cc": [USER.upper()]}, {"cc": [f"u{n}@c.test" for n in range(50)]}, {"cc": ["a@b.test\nX: y"]},
                {"reply_to": "a@b.test\r\nBcc: x@y.test"}, {"reply_to": ""}, {"attachments": files * 11},
                *({"attachments": [{**files[0], **f}]} for f in bad_file)]:
        submit(alice, "bad", 400, "invalid_request", **{**fields, **bad})
    submit(alice, "bad", 413, "content_too_large", attachments=[{**files[0], "content": b64(bytes(10 * 1024 * 1024 + 1))}])
    # Requests stored before these fields existed keep the same digest.
    old = '[["reader@outside.test"],{"subject":"Hello","text":"Body\\n.dot\\n","html":null}]'
    assert sql("SELECT encode(request_digest,'hex') FROM sends WHERE idempotency_key='early' "
               "AND recipients[1]='reader@outside.test' ORDER BY created_at LIMIT 1") == hashlib.sha256(old.encode()).hexdigest()

    spent = call(admin, "GET", "admin")["tenant"]["sent_recipients"]
    fault("defer")
    job = submit(alice, "files", **fields)
    assert call(admin, "GET", "admin")["tenant"]["sent_recipients"] == spent + 3
    waiting(alice, job, "provider_deferred")
    assert submit(alice, "files", **fields) == job
    for change in [{"to": [USER, "Copy@c.test"], "cc": ["more@c.test"]}, {"reply_to": None}, {"attachments": files[:1]},
                   {"attachments": [files[0], {**files[1], "content": b64(every[::-1])}]}]:
        submit(alice, "files", 409, "idempotency_key_reused", **{**fields, **change})
    state = call(alice, "GET", "send/" + job)
    assert (state["subject"], state["reply_to"]) == ("Hello", "Help@one.test"), state
    assert state["attachments"] == [
        {"name": files[0]["name"], "content_type": "text/csv", "size_bytes": len(csv)},
        {"name": "all.bin", "content_type": "application/octet-stream", "size_bytes": 256}], state
    fault()
    state = settled(alice, job, "accepted")
    assert [(r["address"], r["type"]) for r in state["recipients"]] == [
        (USER, "to"), ("Copy@c.test", "cc"), ("more@c.test", "cc")], state
    assert state["attachments"] is state["reply_to"] is state["subject"] is None, state
    [copy] = received(job)
    assert copy["to"] == [USER, "Copy@c.test", "more@c.test"], copy["to"]

    def check(copy):
        msg = email.message_from_string(copy["raw"], policy=email.policy.default)
        assert (msg["To"], msg["Cc"], msg["Reply-To"]) == (USER, "Copy@c.test, more@c.test", "Help@one.test"), msg.items()
        assert msg.get_body(("plain",)).get_content() == "Body\r\n.dot\r\n"
        parts = list(msg.iter_attachments())
        assert [(p.get_filename(), p.get_content_type()) for p in parts] == [
            (files[0]["name"], "text/csv"), ("all.bin", "application/octet-stream")]
        assert [p.get_payload(decode=True) for p in parts] == [csv, every]
    check(copy)

    call(admin, "POST", "admin/suppressions", {"address": "copy@c.test"})
    submit(alice, "cc-blocked", 422, "recipient_suppressed", **fields)
    call(admin, "DELETE", "admin/suppressions/copy@c.test")
    fault("reject-rcpt")
    job = submit(alice, "cc-refused", **{**fields, "cc": ["bad@outside.test"]})
    settled(alice, job, "failed")
    assert received(job) == []
    held = "SELECT count(*) FROM sends WHERE attachments IS NOT NULL OR attachment_bytes>0"
    assert sql(held) == "0"

    # An unknown outcome keeps the files, so that an admin's retry is complete.
    fault("drop")
    job = submit(alice, "files-lost", **fields)
    settled(alice, job, "unknown")
    fault()
    assert sql(held) == "1"
    sql(f"UPDATE sends SET attachment_bytes={250 * 1024 * 1024} WHERE send_id='{job}'")
    submit(alice, "backlog", 429, "attachment_backlog_full", **fields)
    settled(alice, submit(alice, "no-files"), "accepted")
    settled(bob, submit(bob, "other-tenant", **fields), "accepted")
    call(admin, "POST", f"admin/sends/{job}/resolve", {"action": "retry"})
    settled(alice, job, "accepted")
    for copy in (copies := received(job)):
        check(copy)
    assert len(copies) == 2 and sql(held) == "0"
    print("PASS Cc, Reply-To and attachments: bytes, headers, replay, limits, rejection and retry")

    big = os.urandom(10 * 1024 * 1024)
    job = submit(alice, "big", text="é" * (512 * 1024), attachments=[{"name": "big.bin", "content": b64(big)}])
    settled(alice, job, "accepted", 60)
    [copy] = received(job)
    [part] = email.message_from_string(copy["raw"], policy=email.policy.default).iter_attachments()
    assert part.get_payload(decode=True) == big
    for path in (LAB / "out").glob("*.json"):
        if path.stat().st_size > 1024 * 1024:
            path.unlink()
    open_uploads = []
    for _ in range(4):
        sock = socket.create_connection(("127.0.0.1", int(os.environ["FAY_API_PORT"])), 10)
        sock.sendall(f"POST /v1/send HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {alice}\r\nIdempotency-Key: slow\r\n"
                     f"Content-Length: {5 * 1024 * 1024}\r\n\r\n{{".encode())
        open_uploads.append(sock)
    wait_for(lambda: attempt_large(alice) == (429, "too_many_uploads"))
    assert attempt_large(bob) == (400, "invalid_request")
    submit(alice, "small-during-uploads")
    for sock in open_uploads:
        sock.close()
    wait_for(lambda: attempt_large(alice) == (400, "invalid_request"))
    print("PASS largest message through the relay and the limit on parallel uploads")


def sent_copies(admin, mailbox, reader, alice):
    folders = lambda: {f["display_name"]: f for f in call(reader, "GET", "mail/folders")["folders"]}
    shown = folders()
    assert list(shown) == ["INBOX", "Archive", "Drafts", "Junk", "Sent", "Trash"], shown
    assert shown["INBOX"]["id"] is None and shown["Sent"]["special"] == "sent" and shown["Sent"]["messages"] == 0, shown
    sent = shown["Sent"]["id"]
    inbox = sync(reader)["emails"]
    settled(alice, submit(alice, "not-kept"), "accepted")
    path = f"admin/mailboxes/{mailbox}"
    call(admin, "PUT", path, {"active": True, "keep_sent": True})
    job = submit(alice, "kept", cc=["copy@c.test"], html="<p>Hi</p>")
    settled(alice, job, "accepted")
    wait_for(lambda: folders()["Sent"]["messages"] == 1)
    [kept] = call(reader, "GET", f"mail?folder={sent}")["emails"]
    assert (kept["to"], kept["subject"], kept["seen"], kept["folder_id"]) == (USER, "Hello", True, sent), kept
    raw = download(reader, f"{kept['id']}/raw")
    assert b"Cc: <copy@c.test>\r\n" in raw and f"<{job}@one.test>".encode() in raw and b"<p>Hi</p>" in raw, raw[:400]
    assert b"Resend-" not in raw and b"X-SES" not in raw, raw[:400]
    assert sync(reader)["emails"] == inbox and call(reader, "GET", "mail")["emails"] == []
    # The message has left, so a full mailbox only skips the copy.
    tenant = call(admin, "GET", "me")["tenant_id"]
    sql(f"UPDATE tenants SET quota_bytes=1 WHERE tenant_id='{tenant}'")
    # filed_at is set before the copy is stored, so making room again has to
    # wait until the worker has dropped the copy, or it would rightly keep it.
    sql("CREATE SEQUENCE copies_dropped; CREATE FUNCTION copy_dropped() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER "
        "AS $$BEGIN PERFORM nextval('public.copies_dropped'); RETURN NULL; END$$; "
        "CREATE TRIGGER copy_dropped AFTER DELETE ON mail FOR EACH ROW EXECUTE FUNCTION copy_dropped()")
    full = submit(alice, "kept-full")
    settled(alice, full, "accepted")
    wait_for(lambda: sql("SELECT is_called FROM copies_dropped") == "t")
    sql("DROP TRIGGER copy_dropped ON mail; DROP FUNCTION copy_dropped(); DROP SEQUENCE copies_dropped")
    assert sql(f"SELECT filed_at IS NOT NULL FROM sends WHERE send_id='{full}'") == "t"
    assert folders()["Sent"]["messages"] == 1
    sql(f"UPDATE tenants SET quota_bytes=5000000 WHERE tenant_id='{tenant}'")
    call(admin, "PUT", path, {"active": True, "keep_sent": False})
    settled(alice, submit(alice, "kept-off"), "accepted")
    assert folders()["Sent"]["messages"] == 1
    assert sql("SELECT count(*) FROM sends WHERE filed_at IS NOT NULL") == "2"
    print("PASS copies of API sends go to the Sent folder once, without relay headers, outside the INBOX and only when there is room")


def image(url):
    """Load a tracking image the way a mail app would."""
    path = urllib.parse.urlsplit(url).path
    res = urllib.request.urlopen(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}{path}", timeout=10)
    assert res.headers["Content-Type"] == "image/gif" and "no-store" in res.headers["Cache-Control"], dict(res.headers)
    return res.read()


def open_tracking(admin, mailbox, reader, alice, orders):
    path = f"admin/mailboxes/{mailbox}"
    plain = settled(alice, submit(alice, "untracked-html", html="<p>Hi</p>"), "accepted")
    assert (plain["track_opens"], plain["opens"], plain["opened_at"]) == (False, 0, None), plain
    call(admin, "PUT", path, {"active": True, "track_opens": True, "keep_sent": True})
    sent = lambda: call(reader, "GET", "mail/folders")["folders"]
    before = next(f["messages"] for f in sent() if f["special"] == "sent")
    job = submit(alice, "tracked", html="<html><body><p>Hi</p></BODY></html>", cc=["copy@c.test"])
    state = settled(alice, job, "accepted")
    assert state["track_opens"] and state["opens"] == 0 and state["opened_at"] is None, state
    [copy] = received(job)
    html = email.message_from_string(copy["raw"], policy=email.policy.default).get_body(("html",)).get_content()
    start = html.index('<img src="') + len('<img src="')
    url = html[start:html.index('"', start)]
    assert url.startswith(os.environ["FAY_PUBLIC_URL"] + "/o/") and url.endswith(".gif"), url
    assert html.index("<img") < html.index("</BODY>"), html
    # The Sent copy is what the sender wrote, without the image.
    wait_for(lambda: next(f["messages"] for f in sent() if f["special"] == "sent") == before + 1)
    folder = next(f["id"] for f in sent() if f["special"] == "sent")
    raws = [download(reader, f"{e['id']}/raw") for e in call(reader, "GET", f"mail?folder={folder}")["emails"]]
    [kept] = [r for r in raws if f"<{job}@".encode() in r]
    assert b"<p>Hi</p>" in kept and b"/o/" not in kept, kept[-400:]
    gif = image(url)
    assert gif.startswith(b"GIF89a") and len(gif) == 43, gif
    state = call(alice, "GET", "send/" + job)
    # First and last open are taken a moment apart in the same statement.
    first, last = (datetime.fromisoformat(state[k]) for k in ("opened_at", "last_opened_at"))
    assert state["opens"] == 1 and 0 <= (last - first).total_seconds() < 1, state
    assert state["open_possibly_automatic"] is True, state
    # A second load within the quiet period counts once; later loads count again.
    assert image(url) == gif and call(alice, "GET", "send/" + job)["opens"] == 1
    sql(f"UPDATE sends SET opened_at=opened_at-interval '1 hour' WHERE send_id='{job}'")
    time.sleep(10.5)
    image(url)
    state = call(alice, "GET", "send/" + job)
    assert state["opens"] == 2 and state["last_opened_at"] > state["opened_at"], state
    # Unknown and forged tokens get the same image and change nothing.
    forged = url[:-8] + ("A" if url[-8] != "A" else "B") + url[-7:]
    for bad in [forged, "/o/nothing.gif", "/o/" + "A" * 43]:
        assert image(bad) == gif
    assert call(alice, "GET", "send/" + job)["opens"] == 2
    # Opted out, text only, or only this account's own mailboxes: no image.
    skipped = [submit(alice, "track-off", html="<p>Hi</p>", track_opens=False), submit(alice, "track-text"),
               submit(alice, "track-own", html="<p>Hi</p>", to=["orders@one.test"])]
    for one in skipped:
        assert settled(alice, one, "accepted")["track_opens"] is False
        assert all("/o/" not in c["raw"] for c in received(one))
    assert settled(alice, submit(alice, "track-mixed", html="<p>Hi</p>", to=["orders@one.test", USER]), "accepted")["track_opens"]
    # A send from another mailbox follows that mailbox, which tracks nothing.
    assert settled(orders, submit(orders, "track-other", html="<p>Hi</p>"), "accepted")["track_opens"] is False
    # Admins see every send of the account.
    recent = call(admin, "GET", "admin/sends")
    assert not recent["has_more"] and len(recent["sends"]) <= 25, recent
    row = next(r for r in recent["sends"] if r["id"] == job)
    assert row["opens"] == 2 and row["track_opens"] and row["from"] == ALICE and row["recipients"] == 2, row
    detail = call(admin, "GET", f"admin/sends/{job}")
    assert detail["opens"] == 2 and [r["address"] for r in detail["recipients"]] == [USER, "copy@c.test"], detail
    call(alice, "GET", "admin/sends", status=403)
    call(admin, "PUT", path, {"active": True, "track_opens": False, "keep_sent": False})
    actions = [a["action"] for a in call(admin, "GET", "admin")["audit"]]
    assert actions.count("mailbox.opens.on") == 1 and actions.count("mailbox.opens.off") == 1, actions
    off = submit(alice, "track-after", html="<p>Hi</p>")
    assert settled(alice, off, "accepted")["track_opens"] is False
    print("PASS open tracking: an image in tracked HTML API sends only, never in the Sent copy; opens counted once per quiet period; forged tokens ignored")


def page(method, path, body=None):
    req = urllib.request.Request(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}{path}", data=body, method=method)
    try:
        res = urllib.request.urlopen(req, timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    assert res.headers["Content-Type"].startswith("text/html") and "unsafe" not in res.headers["Content-Security-Policy"]
    return res.status, res.read().decode()


def unsubscribe_links(admin, alice):
    member = "list@c.test"
    submit(alice, "bulk-two", 400, "unsubscribe_needs_one_recipient", to=[member, "x@c.test"], unsubscribe=True)
    submit(alice, "bulk-cc", 400, "unsubscribe_needs_one_recipient", to=[member], cc=["x@c.test"], unsubscribe=True)
    job = submit(alice, "bulk-1", to=[member], html="<p>News</p>", unsubscribe=True)
    assert settled(alice, job, "accepted")["unsubscribe"] is True
    [copy] = received(job)
    msg = email.message_from_string(copy["raw"], policy=email.policy.default)
    link = msg["List-Unsubscribe"].strip("<>")
    assert msg["List-Unsubscribe-Post"] == "List-Unsubscribe=One-Click", copy["raw"][:600]
    assert link.startswith(os.environ["FAY_PUBLIC_URL"] + "/u/"), link
    path = urllib.parse.urlsplit(link).path
    # Opening the page changes nothing; it asks first.
    status, html = page("GET", path)
    assert status == 200 and "Unsubscribe</button>" in html and ALICE in html, html
    blocked = lambda: [x for x in call(admin, "GET", "admin")["suppressions"] if x["address"] == member]
    assert blocked() == []
    # The mail app's one-click POST, then a repeat from the page.
    status, html = page("POST", path, b"List-Unsubscribe=One-Click")
    assert status == 200 and "You are unsubscribed" in html, html
    assert page("POST", path, b"")[0] == 200
    assert [x["reason"] for x in blocked()] == ["unsubscribed"], blocked()
    actions = [a["action"] for a in call(admin, "GET", "admin")["audit"]]
    assert actions.count("suppression.unsubscribed") == 1, actions
    # Later bulk mail is refused; mail without a link still goes out.
    submit(alice, "bulk-2", 422, "recipient_suppressed", to=[member], text="More news", unsubscribe=True)
    assert batch(admin, alice, 422, "bulk-batch", [{"to": [USER], "subject": "a", "text": "a", "unsubscribe": True},
                                                  {"to": [member], "subject": "b", "text": "b", "unsubscribe": True}])["index"] == 1
    settled(alice, submit(alice, "receipt", to=[member], text="Your receipt"), "accepted")
    for bad in [path[:-2] + ("AA" if not path.endswith("AA") else "BB"), "/u/nothing"]:
        assert page("GET", bad)[0] == 404 and page("POST", bad)[0] == 404
    call(admin, "DELETE", "admin/suppressions/" + member)
    print("PASS one-click unsubscribe: headers on bulk sends to one recipient, a page that asks, a POST that blocks later bulk mail only")


def at(**ahead):
    return (datetime.now(timezone.utc) + timedelta(**ahead)).isoformat()


def scheduled_sends(admin, mailbox, alice, orders):
    for bad in ["tomorrow", "2030-01-01T09:00:00", "2026-02-30T09:00:00Z", at(minutes=-10), at(days=31)]:
        submit(alice, "when", 400, "invalid_send_at", send_at=bad)
    used = lambda: tuple(call(admin, "GET", "admin")["tenant"][k] for k in ("sent_recipients", "month_recipients"))
    before = used()
    soon = at(seconds=6)
    job = submit(alice, "soon", send_at=soon)
    assert submit(alice, "soon", send_at=soon) == job
    submit(alice, "soon", 409, "idempotency_key_reused")
    far = submit(alice, "far", to=[USER, "two@c.test"], send_at=at(days=20))
    assert used() == tuple(n + 3 for n in before), (before, used())
    state = call(alice, "GET", "send/" + job)
    assert state["status"] == "queued" and state["attempts"] == 0, state
    assert datetime.fromisoformat(state["send_at"]) == datetime.fromisoformat(soon), state
    assert received(job) == []
    settled(alice, job, "accepted")
    assert datetime.now(timezone.utc) >= datetime.fromisoformat(soon)
    [copy] = received(job)
    sent = email.message_from_string(copy["raw"], policy=email.policy.default)["Date"].datetime
    assert abs(sent - datetime.fromisoformat(soon)) < timedelta(seconds=2), (sent, soon)
    # The request can be repeated after its time has passed.
    sql(f"UPDATE sends SET created_at=created_at-interval '1 hour' WHERE send_id='{job}'")
    assert submit(alice, "soon", send_at=soon) == job
    # Retries get their 24 hours from the scheduled time.
    assert sql(f"SELECT extract(epoch FROM expires_at-send_at)::int FROM sends WHERE send_id='{far}'") == "86400"

    call(orders, "POST", f"send/{far}/cancel", status=404)
    assert call(alice, "POST", f"send/{far}/cancel")["status"] == "cancelled"
    assert call(alice, "POST", f"send/{far}/cancel")["status"] == "cancelled"
    assert used() == tuple(n + 1 for n in before), (before, used())
    gone = call(alice, "GET", "send/" + far)
    assert (gone["status"], gone["subject"], gone["error"]) == ("cancelled", None, None), gone
    assert call(alice, "POST", f"send/{job}/cancel", status=409)["error"] == "send_not_waiting"
    # An admin can cancel what a revoked key left behind.
    left = submit(alice, "left", send_at=at(days=2))
    call(alice, "POST", f"admin/sends/{left}/cancel", status=403)
    call(admin, "POST", f"admin/sends/{left}/cancel")
    assert "send.cancelled" in [a["action"] for a in call(admin, "GET", "admin")["audit"]]

    # Revoking a key counts its scheduled mail, and cancels it only when asked.
    leaked = call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": "mail:send"})
    jobs = [submit(leaked["token"], f"leak-{n}", send_at=at(days=5)) for n in range(3)]
    kept = submit(alice, "kept-scheduled", send_at=at(days=5))
    assert call(admin, "GET", "admin")["scheduled"][leaked["key_id"]] == 3
    before = used()
    path = "admin/keys/" + leaked["key_id"]
    assert call(admin, "DELETE", path) == {"revoked": True, "scheduled": 3, "cancelled": 0}
    assert {call(alice, "GET", "send/" + j)["status"] for j in jobs} == {"queued"}
    assert call(admin, "DELETE", path + "?cancel_scheduled=true") == {"revoked": True, "scheduled": 0, "cancelled": 3}
    assert {call(alice, "GET", "send/" + j)["status"] for j in jobs} == {"cancelled"}
    assert used() == tuple(n - 3 for n in before), (before, used())
    assert call(alice, "POST", f"send/{kept}/cancel")["status"] == "cancelled"

    # Suppressions and a pause are checked again when the send is due.
    blocked = submit(alice, "blocked-later", to=["later@c.test"], send_at=at(days=1))
    paused = submit(alice, "paused-later", send_at=at(days=1))
    call(admin, "POST", "admin/suppressions", {"address": "later@c.test"})
    due = "UPDATE sends SET next_attempt_at=now() WHERE send_id='{}'"
    sql(due.format(blocked))
    assert settled(alice, blocked, "failed")["error"] == "recipient_suppressed"
    call(admin, "DELETE", "admin/suppressions/later@c.test")
    tenant = call(admin, "GET", "me")["tenant_id"]
    sql(f"UPDATE tenants SET paused_at=now(),paused_until=now()+interval '1 day' WHERE tenant_id='{tenant}'")
    try:
        sql(due.format(paused))
        wait_for(lambda: sql(f"SELECT status||' '||error FROM sends WHERE send_id='{paused}'") == "failed account_paused")
    finally:
        sql(f"UPDATE tenants SET paused_at=NULL,paused_until=NULL WHERE tenant_id='{tenant}'")
    assert received(blocked) == received(paused) == received(far) == received(left) == []
    # Bounce rates count a scheduled send from when it was due.
    stats = f"SELECT recipients FROM fay_sending_stats('{tenant}',now()-interval '7 days')"
    counted = int(sql(stats))
    sql(f"UPDATE sends SET created_at=now()-interval '20 days' WHERE send_id='{job}'")
    assert int(sql(stats)) == counted
    sql(f"UPDATE sends SET created_at=now() WHERE send_id='{job}'")
    print("PASS scheduled sends: time checks, sent when due, limits, cancelling, and checks repeated when due")


def threading_headers(admin, mailbox, alice):
    """Returns a send from a named key, for the delivery event checks."""
    for bad in [{"in_reply_to": ""}, {"in_reply_to": "<a@b>\r\nBcc: x@y.test"}, {"in_reply_to": "<a@b> <c@d>"},
                {"references": ["<a@b", "c@d"]}, {"references": ["a@b"] * 51}, {"from_name": "Boss"}]:
        submit(alice, "bad", 400, "invalid_request", **bad)
    name = 'Zoë "Help" <x@y.test>, Support'
    key = call(admin, "POST", "admin/keys", {"mailbox_id": mailbox, "scope": "mail:send", "from_name": name})
    assert key["from_name"] == name
    assert {k["key_id"]: k["from_name"] for k in call(admin, "GET", "admin")["keys"]}[key["key_id"]] == name

    def headers(key, idem, **fields):
        job = submit(key, idem, **fields)
        state = settled(key, job, "accepted")
        [copy] = received(job)
        msg = email.message_from_string(copy["raw"], policy=email.policy.default)
        assert state["message_id"] == msg["Message-ID"].strip() == f"<{job}@one.test>", state
        [sender] = msg["From"].addresses
        assert sender.addr_spec == ALICE and copy["from"].startswith(f"MAIL FROM:<{ALICE}>"), copy["from"]
        return job, sender.display_name, (msg["In-Reply-To"] or "").split(), (msg["References"] or "").split()
    first, parent = "<CAF+first=1@mail.outside.test>", "<second$x@outside.test>"
    # The API reports Message-IDs of received mail without brackets.
    job, shown, reply, references = headers(key["token"], "thread", in_reply_to=parent.strip("<>"), references=[first])
    assert (shown, reply, references) == (name, [parent], [first, parent])
    assert headers(alice, "thread-2", in_reply_to=parent)[1:] == ("", [parent], [parent])
    many = [f"<{n}.{'x' * 60}@outside.test>" for n in range(50)]
    assert headers(alice, "thread-3", references=many)[1:] == ("", [], many)
    # The name belongs to the key, so another key can repeat the same request.
    body = json.dumps({"to": [USER], "subject": "Hello", "text": "Body\n.dot\n", "in_reply_to": parent,
                       "references": [first]}).encode()
    again = request("send", body, {"Authorization": "Bearer " + alice, "Content-Type": "application/json",
                                   "Idempotency-Key": "thread"}, 202)
    assert again == {"id": job, "status": "accepted", "message_id": f"<{job}@one.test>"}, again
    submit(alice, "thread", 409, "idempotency_key_reused", in_reply_to=first)
    print("PASS reply threading, Message-ID and a display name per key")
    return job


def exercise(worker, sns_paths, ses, lock):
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
    server = call(a, "GET", "admin/server")
    assert server["mode"] == "self-hosted" and server["relay"] is None and server["storage"]["backend"] in ("local", "s3"), server
    assert call(a, "GET", "admin")["relay_active"] is None
    call(alice, "GET", "admin/server", None, 403)
    # Two tenants share a provider and must never share credentials.
    call(a, "PUT", "admin/relay", {"provider": "resend", "password": "key-one"})
    call(b, "PUT", "admin/relay", {"provider": "resend", "password": "key-two"})
    early = submit(alice, "early")
    waiting(alice, early, "relay_not_deployed")
    # Saved settings stay inactive until the operator restarts the relay.
    assert call(a, "GET", "admin/server")["relay"] == {"provider": "resend", "region": None, "active": False}
    assert call(a, "GET", "admin")["relay_active"] is False
    relay("up", "-d", "provider")
    relay("apply")
    wait_for(lambda: call(a, "GET", "admin")["relay_active"] is True)
    assert call(a, "GET", "admin/server")["relay"]["active"] is True
    assert "password" not in json.dumps(call(a, "GET", "admin/server"))
    config = Path(".local/relay/maddy.conf")
    assert config.stat().st_mode & 0o777 == 0o600
    result = settled(alice, early, "accepted")
    assert result["recipients"] == [{"address": USER, "type": "to", "delivery": None, "updated_at": None, "reason": None}], result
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

    attachments(a, alice, bob)
    sent_copies(a, mailbox, reader, alice)
    open_tracking(a, mailbox, reader, alice, orders)
    unsubscribe_links(a, alice)
    scheduled_sends(a, mailbox, alice, orders)
    threading_headers(a, mailbox, alice)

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
    bounce = {"event_id": "msg_fixed", "bounce": {"type": "Permanent", "subType": "General",
              "message": "No such mailbox", "diagnosticCode": ["smtp; 550 5.1.1 unknown\r\nuser"]}}
    resend_event(one, secrets[0], "bounced", early, **bounce)
    resend_event(one, secrets[0], "bounced", early, **bounce)
    assert sql("SELECT count(*) FROM send_events WHERE event_id='msg_fixed'") == "1"
    bounced = call(alice, "GET", "send/" + early)["recipients"][0]
    assert (bounced["delivery"], bounced["reason"]) == (
        "bounced", {"type": "permanent", "detail": "smtp; 550 5.1.1 unknown  user"}), bounced
    submit(alice, "blocked", 422, "recipient_suppressed", to=[USER.upper()])
    settled(bob, submit(bob, "not-blocked"), "accepted")
    call(b, "DELETE", "admin/suppressions/" + USER, status=404)
    call(a, "DELETE", "admin/suppressions/" + USER)
    resend_event(one, secrets[0], "bounced", early, bounce={"type": "Temporary"})
    assert call(a, "GET", "admin")["suppressions"] == []
    print("PASS Resend signatures, tenant-safe correlation, replay and suppression")

    # Switch tenant one to SES while tenant two has a submission in flight.
    relay_settings = {"provider": "ses", "region": "us-west-2", "username": "AKIASYNTHETIC", "password": "ses/pass+1=",
                      "configuration_set": "faymail-events"}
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
    assert "X-SES-CONFIGURATION-SET: faymail-events\r\n" in copy["raw"]
    assert "CONFIGURATION-SET" not in received(flight)[0]["raw"]
    settled(bob, submit(bob, "after-restart"), "accepted")
    # One per tenant relay and one for platform sending.
    wait_for(lambda: len(list(Path(".local/relay/sockets").glob("*.sock"))) == 3)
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
    assert call(alice, "GET", "send/" + moved)["message_id"] is None
    mail = {"timestamp": now(), "messageId": "0101-final-000000", "destination": [USER], "tags": {"faymail": [moved]}}
    delivery = {"eventType": "Delivery", "mail": mail, "delivery": {"timestamp": now(), "recipients": [USER]}}
    sns_event(one, delivery, tamper=True, status=401)
    sns_event(one, delivery, topic=TOPIC + "-other", status=401)
    sns_event(two, delivery, status=404)
    assert sns_event(one, delivery)["matched"]
    # One topic can reach several tenants. A bounce for mail that is not this
    # tenant's must not suppress the address here.
    stray = {"eventType": "Bounce", "mail": {**mail, "tags": {"faymail": [str(uuid.uuid4())]}},
             "bounce": {"bounceType": "Permanent", "bounceSubType": "General", "timestamp": now(),
                        "bouncedRecipients": [{"emailAddress": "stranger@c.test"}]}}
    assert not sns_event(one, stray)["matched"]
    assert "stranger@c.test" not in json.dumps(call(a, "GET", "admin")["suppressions"])
    state = call(alice, "GET", "send/" + moved)
    assert state["recipients"][0]["delivery"] == "delivered"
    assert state["message_id"] == "<0101-final-000000@us-west-2.amazonses.com>", state
    headers = [{"name": "Message-ID", "value": f"<{crashed}@one.test>"}]
    complaint = {"notificationType": "Complaint", "mail": {"timestamp": now(), "headers": headers},
                 "complaint": {"complaintFeedbackType": "abuse", "timestamp": now(), "complainedRecipients": [{"emailAddress": USER}]}}
    assert sns_event(one, complaint)["matched"]
    state = call(alice, "GET", "send/" + crashed)
    assert state["status"] == "accepted" and state["recipients"][0]["reason"] == {"type": "abuse", "detail": None}, state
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

    tenant = call(b, "GET", "admin")["tenant"]
    call(b, "PUT", "admin/sending", {"daily_recipients": 1000})
    month = int(sql(f"SELECT month_recipients FROM tenants WHERE tenant_id='{tenant['tenant_id']}'"))
    assert month >= 1 and sql(f"SELECT sent_month = date_trunc('month', now() AT TIME ZONE 'UTC')::date FROM tenants WHERE tenant_id='{tenant['tenant_id']}'") == "t"
    sql(f"UPDATE tenants SET monthly_recipients={month + 1} WHERE tenant_id='{tenant['tenant_id']}'")
    submit(bob, "month", 429, "monthly_recipient_limit", to=["a@c.test", "b@c.test"])
    settled(bob, submit(bob, "month-one", to=["a@c.test"]), "accepted")
    submit(bob, "month-full", 429, "monthly_recipient_limit", to=["a@c.test"])
    sql(f"UPDATE tenants SET sent_month = sent_month - interval '1 month' WHERE tenant_id='{tenant['tenant_id']}'")
    settled(bob, submit(bob, "next-month", to=["a@c.test"]), "accepted")
    assert sql(f"SELECT month_recipients FROM tenants WHERE tenant_id='{tenant['tenant_id']}'") == "1"
    sql(f"UPDATE tenants SET monthly_recipients=NULL WHERE tenant_id='{tenant['tenant_id']}'")
    print("PASS monthly recipient limit and its reset at the start of a month")

    batches(b, bob, reader)
    recipient_domains(a, alice)
    urgent_sends(a, b, alice, bob, worker)
    large_sends(a, b, alice, bob, worker)

    platform(ses, lock)
    return alice, early


def batch(admin, key, status=202, idem="batch", messages=None, raw=None):
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json"}
    if idem:
        headers["Idempotency-Key"] = idem
    body = raw if raw is not None else json.dumps(messages).encode()
    return request("send/batch", body, headers, status)


def batches(b, bob, reader):
    def one(n, **extra):
        return {"to": [f"user{n}@c.test"], "subject": f"Batch {n}", "text": f"Hello {n}", **extra}

    def queued():
        return sql("SELECT count(*) FROM sends WHERE idempotency_key LIKE 'batch%'")

    batch(b, bob, 400, idem=None, messages=[one(0)])
    batch(b, reader, 403, messages=[one(0)])
    for bad in ([], [one(n) for n in range(101)], {"to": ["a@c.test"]}):
        assert batch(b, bob, 400, messages=bad)["error"] == "invalid_request"
    batch(b, bob, 400, raw=b"[{")
    failed = batch(b, bob, 400, messages=[one(0), one(1, to=["a@b.test\r\nX: y"])])
    assert failed == {"error": "invalid_request", "index": 1}, failed
    files = [{"name": "a.txt", "content": b64(b"a")}]
    assert batch(b, bob, 400, messages=[one(0, attachments=files)])["index"] == 0
    assert queued() == "0"

    messages = [one(0), one(1, cc=["copy@c.test"]), one(2, html="<p>2</p>", reply_to="help@two.test")]
    sent = batch(b, bob, messages=messages)["data"]
    ids = [s["id"] for s in sent]
    assert len(set(ids)) == 3 and all(s["status"] == "queued" for s in sent), sent
    for n, job in enumerate(ids):
        settled(bob, job, "accepted")
        [copy] = received(job)
        assert copy["to"] == [f"user{n}@c.test"] + (["copy@c.test"] if n == 1 else []), copy
        assert f"Subject: Batch {n}" in copy["raw"]
    assert [s["id"] for s in batch(b, bob, messages=messages)["data"]] == ids
    # Each message's key is the batch key with its position.
    assert submit(bob, "batch/2", **messages[2]) == ids[2]
    changed = batch(b, bob, 409, messages=[one(0), one(1, subject="Other")])
    assert changed == {"error": "idempotency_key_reused", "index": 1}, changed
    assert queued() == "3"
    print("PASS batch validation, per-message keys, replay and delivery")

    call(b, "POST", "admin/suppressions", {"address": "user5@c.test"})
    blocked = batch(b, bob, 422, idem="batch-b", messages=[one(3), one(4), one(5)])
    assert blocked == {"error": "recipient_suppressed", "index": 2}, blocked
    assert queued() == "3"
    call(b, "DELETE", "admin/suppressions/user5@c.test")
    spent = call(b, "GET", "admin")["tenant"]["sent_recipients"]
    call(b, "PUT", "admin/sending", {"daily_recipients": spent + 2})
    over = batch(b, bob, 429, idem="batch-c", messages=[one(6), one(7), one(8)])
    assert over == {"error": "daily_recipient_limit", "index": 2}, over
    assert queued() == "3" and call(b, "GET", "admin")["tenant"]["sent_recipients"] == spent
    call(b, "PUT", "admin/sending", {"daily_recipients": 1000})
    print("PASS a batch is queued whole or not at all, and names the failing message")


def together(copies):
    """The most copies that the provider was busy with at the same moment."""
    return max(sum(c["started"] <= x["started"] < c["ended"] for c in copies) for x in copies)


def recipient_domains(a, alice):
    """Only a clear answer from DNS refuses a recipient."""
    submit(alice, "typo", to=["a@gone.test"])  # DNS did not answer, so it passes.
    zone({("MX", "good.test"): ["10 mx.good.test."], ("MX", "null.test"): ["0 ."], ("MX", "down.test"): None})
    dig = Path("dig")
    known = dig.read_text()
    dig.write_text(known.replace("status=NOERROR\n", "status=NOERROR\ncase \"$6\" in missing*) status=NXDOMAIN;; slow.test.) sleep 9;; esac\n"))
    try:
        for n, domain in enumerate(["good.test", "plain.test", "down.test"]):
            submit(alice, f"domain-{n}", to=[f"a@{domain}"])
        submit(alice, "domain-x", 422, "no_such_domain", to=["a@MISSING.test"])
        submit(alice, "domain-x", 422, "no_such_domain", to=["a@good.test"], cc=["b@missing.test"])
        submit(alice, "domain-x", 422, "domain_takes_no_mail", to=["a@null.test"])
        start = time.monotonic()
        submit(alice, "domain-slow", to=["a@slow.test"])
        assert time.monotonic() - start < 5
        one = lambda to: {"to": [to], "subject": "Hello", "text": "Hi"}
        refused = batch(a, alice, 422, idem="domains", messages=[one("a@good.test"), one("a@missing2.test")])
        assert refused == {"error": "no_such_domain", "index": 1}, refused
        assert sql("SELECT count(*) FROM sends WHERE idempotency_key='domain-x'") == "0"
    finally:
        dig.write_text(known)
    print("PASS a domain that does not exist or takes no mail is refused, and a DNS failure or delay is not")


def urgent_sends(a, b, alice, bob, worker):
    """Codes pass a queue of news, and one account's queue does not hold up another."""
    code = {"to": ["code@c.test"], "subject": "Your code", "text": "123456", "priority": "urgent"}
    submit(alice, "p", 400, "urgent_needs_one_recipient", **{**code, "to": ["a@c.test", "b@c.test"]})
    submit(alice, "p", 400, "urgent_needs_one_recipient", **code, cc=["b@c.test"])
    submit(alice, "p", 400, "bulk_mail_not_urgent", **code, unsubscribe=True)
    submit(alice, "p", 400, **{**code, "priority": "high"})
    # The priority is not part of the message: a repeated key returns the first job.
    plain = submit(alice, "priority", to=["a@c.test"])
    assert submit(alice, "priority", to=["a@c.test"], priority="normal") == plain
    assert settled(alice, plain, "accepted")["priority"] == "normal"

    for admin in (a, b):
        call(admin, "PUT", "admin/sending", {"daily_recipients": 1000})
    worker.kill()
    for name, value in [("FAY_SEND_WORKERS", "2"), ("FAY_SEND_WORKERS", "x"), ("FAY_PLATFORM_SEND_PER_SECOND", "0.1")]:
        refused = sp.run([BIN, "send-worker"], env={**os.environ, "FAY_SEND_PER_ACCOUNT": "4", name: value},
                         capture_output=True, text=True, timeout=30)
        assert refused.returncode and "FAY_" in refused.stderr, refused.stderr
    news = lambda who, n: [{"to": [f"{who}{i}@c.test"], "subject": f"News {i}", "text": "News"} for i in range(n)]
    ids = lambda sent: [m["id"] for m in sent["data"]]
    long = ids(batch(a, alice, idem="news", messages=news("one", 40)))
    short = ids(batch(b, bob, idem="news", messages=news("two", 4)))
    codes = ids(batch(a, alice, idem="codes", messages=[code] * 6))
    assert call(alice, "GET", "send/" + codes[0])["priority"] == "urgent"
    fault("slow")
    os.environ.update(FAY_SEND_WORKERS="6", FAY_SEND_PER_ACCOUNT="4")
    try:
        worker.start()
        copy = lambda job: received(job)[0]
        wait_for(lambda: sum(bool(received(j)) for j in long) >= 6, 60)
        # The queue runs with every normal place taken. A late code uses the free one.
        late = submit(alice, "late", **code)
        wait_for(lambda: received(late), 30)
        for job in [*long, *short, *codes, late]:
            settled(alice if job not in short else bob, job, "accepted", 60)
    finally:
        fault()
        worker.kill()
        del os.environ["FAY_SEND_WORKERS"], os.environ["FAY_SEND_PER_ACCOUNT"]
        worker.start()
    one = [copy(j) for j in [*long, *codes, late]]
    normal = [copy(j) for j in long]
    first = sorted(c["started"] for c in normal)
    assert all(len(received(j)) == 1 for j in [*long, *short, *codes, late])
    assert max(copy(j)["started"] for j in codes) < first[3], "codes waited behind news"
    assert copy(late)["started"] < first[-12], "a late code waited for the queue"
    assert max(copy(j)["started"] for j in short) < first[12], "a long queue held up another account"
    # Never more than its places, all of them used, the last one only by codes.
    assert together(one) == 4 and together(normal) == 3, (together(one), together(normal))
    print("PASS urgent sends pass a queue of 40 on a slow provider, a second account is not held up, places are kept")

    # An earlier release's worker still finds its work.
    worker.kill()
    old = submit(alice, "old-worker", to=["a@c.test"], priority="urgent")
    assert sql("SELECT send FROM fay_claim_send(true)") == old
    sql(f"UPDATE sends SET lease_expires_at=now() WHERE send_id='{old}'")
    worker.start()
    settled(alice, old, "accepted")
    print("PASS an earlier release claims urgent sends, and an expired claim is taken over")


def large_sends(a, b, alice, bob, worker):
    """Many full-size messages at once stay within a small container's memory, and codes pass them."""
    tenants = "(SELECT tenant_id FROM domains WHERE domain IN ('one.test','two.test'))"
    before = sql(f"SELECT json_agg(json_build_array(tenant_id,quota_bytes)) FROM tenants WHERE tenant_id IN {tenants}")
    boxes = sql(f"SELECT json_agg(json_build_array(mailbox_id,keep_sent)) FROM mailboxes WHERE tenant_id IN {tenants}")
    sql(f"UPDATE tenants SET quota_bytes=1000000000 WHERE tenant_id IN {tenants}; UPDATE mailboxes SET keep_sent=receives WHERE tenant_id IN {tenants}")
    worker.kill()
    big = b64(os.urandom(10 * 1024 * 1024 - 1000))
    keys = [alice, bob] * 4
    jobs = [(key, submit(key, f"big-{n}", to=["big@c.test"], attachments=[{"name": "a.bin", "content": big}])) for n, key in enumerate(keys)]
    fault("slow")
    changes = {"FAY_SEND_WORKERS": "16", "FAY_SEND_PER_ACCOUNT": "8", "MALLOC_ARENA_MAX": "2", "MALLOC_MMAP_THRESHOLD_": "262144"}
    os.environ.update(changes)
    top, code = 0, None
    try:
        worker.start()
        status = Path(f"/proc/{worker.proc.pid}/status")
        end = time.monotonic() + 120
        while sql("SELECT count(*) FROM sends WHERE status IN ('queued','submitting')") != "0" or not code:
            assert time.monotonic() < end and worker.proc.poll() is None, "large sends did not finish"
            top = max(top, *(int(line.split()[1]) for line in status.read_text().splitlines() if line.startswith("RssAnon")))
            if not code and received(jobs[0][1]):
                code = submit(alice, "big-code", to=["code@c.test"], text="1", priority="urgent")
            time.sleep(.02)
    finally:
        fault()
        worker.kill()
        for name in changes:
            del os.environ[name]
        worker.start()
    copies = [received(job)[0] for _, job in jobs]
    assert all(call(key, "GET", "send/" + job)["status"] == "accepted" for key, job in jobs)
    assert received(code)[0]["started"] < sorted(c["started"] for c in copies)[-2], "a code waited for large sends"
    assert top < 100 * 1024, f"{top} KiB"
    for tenant, quota in json.loads(before):
        sql(f"UPDATE tenants SET quota_bytes={quota} WHERE tenant_id='{tenant}'")
    for box, keep in json.loads(boxes):
        sql(f"UPDATE mailboxes SET keep_sent={keep} WHERE mailbox_id='{box}'")
    print(f"PASS eight 10 MB messages on 16 workers need {top // 1024} MB, and a code passes them")


def pace(key, worker):
    """The platform's limit counts recipients, whatever the number of workers."""
    worker.kill()
    os.environ.update(FAY_SEND_WORKERS="8", FAY_SEND_PER_ACCOUNT="8", FAY_PLATFORM_SEND_PER_SECOND="2")
    try:
        body = lambda n: {"to": [f"p{n}-{i}@c.test" for i in range(2)], "subject": f"Pace {n}", "text": "Pace"}
        jobs = [submit(key, f"pace-{n}", **body(n)) for n in range(6)]
        worker.start()
        for job in jobs:
            settled(key, job, "accepted")
    finally:
        worker.kill()
        for name in ["FAY_SEND_WORKERS", "FAY_SEND_PER_ACCOUNT", "FAY_PLATFORM_SEND_PER_SECOND"]:
            del os.environ[name]
        worker.start()
    times = sorted(received(j)[0]["started"] for j in jobs)
    # Six messages with two recipients each: one a second, less a little jitter.
    assert times[-1] - times[0] > 4, times
    print("PASS platform sending keeps to its recipients a second")


def platform(ses, lock):
    """A tenant without a relay of its own sends through the operator's SES account."""
    admin = json.loads(cli("tenant-create", "three.test", "5000000"))["token"]
    tenant = call(admin, "GET", "me")["tenant_id"]
    name, box = "faymail-" + tenant.replace("-", ""), "6f1c2c1e-0000-4000-8000-000000000033"
    sql(f"""INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES('{tenant}','three.test','x',now());
        INSERT INTO mailboxes(tenant_id,mailbox_id,domain,address) VALUES('{tenant}','{box}','three.test','news@three.test')""")
    key = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})["token"]
    wait_for(lambda: sql(f"SELECT ses_state FROM domains WHERE domain='three.test'") == "pending")
    arn = sql(f"SELECT ses_tenant_arn FROM tenants WHERE tenant_id='{tenant}'")
    with lock:
        assert ses["tenants"] == {name: arn}, ses["tenants"]
        assert ses["auth"] == {"AWS4-HMAC-SHA256 Credential=AKIAKEYS"}, ses["auth"]
        found = ses["identities"]["three.test"]
        assert found["set"] == PLATFORM_SET and found["tags"] == [{"Key": "faymail-tenant", "Value": tenant}], found
        assert (name, f"arn:aws:ses:us-west-2:{ACCOUNT}:configuration-set/{PLATFORM_SET}") in ses["links"]
        assert (name, f"arn:aws:ses:us-west-2:{ACCOUNT}:identity/three.test") in ses["links"]
    [domain] = call(admin, "GET", "admin")["domains"]
    assert domain["ses_state"] == "pending" and domain["ses_dkim"] == ["three0", "three1", "three2"], domain
    submit(key, "platform", 409, "sending_domain_pending")
    with lock:
        ses["identities"]["three.test"]["verified"] = True
    wait_for(lambda: sql("SELECT ses_state FROM domains WHERE domain='three.test'") == "verified")
    job = submit(key, "platform")
    settled(key, job, "accepted")
    [copy] = received(job)
    raw = copy["raw"].replace("\r\n\t", " ").replace("\r\n ", " ")
    assert (copy["host"], copy["login"]) == (SES, ["AKIAPLATFORM", "platform/pass+1="]), copy
    assert f"X-SES-TENANT: {name}\r\n" in raw and f"X-SES-CONFIGURATION-SET: {PLATFORM_SET}\r\n" in raw, raw
    assert f"X-SES-MESSAGE-TAGS: faymail={job}, faymail-tenant={tenant}\r\n" in raw, raw
    print("PASS platform SES tenant, DKIM identity, domain readiness and platform relay")

    mail = {"timestamp": now(), "messageId": "0101-platform-0000", "destination": [USER],
            "tags": {"faymail": [job], "faymail-tenant": [tenant]}}
    delivery = {"eventType": "Delivery", "mail": mail, "delivery": {"timestamp": now(), "recipients": [USER]}}
    hook = "callbacks/ses-platform"
    sns_event(None, delivery, topic=TOPIC, path=hook, status=401)
    sns_event(None, delivery, topic=PLATFORM_TOPIC, path=hook, tamper=True, status=401)
    one = sql("SELECT tenant_id FROM domains WHERE domain='one.test'")
    other = {**delivery, "mail": {**mail, "tags": {"faymail": [job], "faymail-tenant": [one]}}}
    assert not sns_event(None, other, topic=PLATFORM_TOPIC, path=hook)["matched"]
    assert sns_event(None, delivery, topic=PLATFORM_TOPIC, path=hook)["matched"]
    assert call(key, "GET", "send/" + job)["recipients"][0]["delivery"] == "delivered"
    print("PASS platform SES events pinned to the platform topic and found by tenant tag")

    with lock:
        ses["status"][arn] = "DISABLED"
    wait_for(lambda: sql(f"SELECT send_hold->>'reason' FROM tenants WHERE tenant_id='{tenant}'") == "provider")
    assert sql(f"SELECT send_hold->>'cause' FROM tenants WHERE tenant_id='{tenant}'") == "Bounce rate above the limit"
    submit(key, "paused", 403, "sending_held")
    with lock:
        ses["status"][arn] = "ENABLED"
    wait_for(lambda: sql(f"SELECT send_held_at IS NULL FROM tenants WHERE tenant_id='{tenant}'") == "t")
    settled(key, submit(key, "paused"), "accepted")
    # A hold the operator set is not lifted by SES.
    sql(f"""UPDATE tenants SET send_held_at=now(), send_hold='{{"reason":"bounces"}}' WHERE tenant_id='{tenant}'""")
    sql(f"UPDATE tenants SET ses_checked_at=NULL WHERE tenant_id='{tenant}'")
    wait_for(lambda: sql(f"SELECT ses_checked_at IS NOT NULL FROM tenants WHERE tenant_id='{tenant}'") == "t")
    assert sql(f"SELECT send_hold->>'reason' FROM tenants WHERE tenant_id='{tenant}'") == "bounces"
    sql(f"UPDATE tenants SET send_held_at=NULL, send_hold=NULL WHERE tenant_id='{tenant}'")
    print("PASS an SES pause holds sending and its end releases only that hold")

    with lock:
        ses["identities"]["taken.test"] = {"set": "other", "tags": [], "verified": True, "tokens": []}
    sql(f"""INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES
        ('{tenant}','taken.test','x',now()), ('{tenant}','gone.test','x',now())""")
    wait_for(lambda: sql("SELECT string_agg(ses_state,',' ORDER BY domain) FROM domains WHERE domain IN ('taken.test','gone.test')") == "pending,conflict")
    sql("DELETE FROM domains WHERE domain IN ('taken.test','gone.test')")
    wait_for(lambda: sql("SELECT count(*) FROM ses_cleanup") == "0")
    with lock:
        assert "gone.test" not in ses["identities"] and "taken.test" in ses["identities"], ses["identities"]
        assert ("DELETE", "/v2/email/identities/taken.test") not in ses["calls"]
    sql(f"UPDATE tenants SET deleting_at=now() WHERE tenant_id='{tenant}'")
    maintain = sp.Popen([BIN, "maintain"])
    try:
        wait_for(lambda: sql(f"SELECT count(*) FROM tenants WHERE tenant_id='{tenant}'") == "0")
    finally:
        maintain.terminate()
        maintain.wait()
    wait_for(lambda: sql("SELECT count(*) FROM ses_cleanup") == "0")
    with lock:
        assert name not in ses["tenants"] and "three.test" not in ses["identities"], ses
    print("PASS an identity outside FayMail is never used or removed; deleted domains and accounts leave SES")


def platform_hook(secret, kind, job, to=USER, status=200, key=None, **data):
    body = json.dumps({"type": "email." + kind, "created_at": now(), "data": {
        "email_id": "provider-id", "message_id": f"<{job}@four.test>", "to": [to], **data}}).encode()
    msg, stamp = os.urandom(8).hex(), str(int(time.time()))
    mac = hmac.new(key or base64.b64decode(secret.removeprefix("whsec_")), f"{msg}.{stamp}.".encode() + body, hashlib.sha256)
    headers = {"svix-id": msg, "svix-timestamp": stamp, "svix-signature": "v1," + base64.b64encode(mac.digest()).decode()}
    return request("callbacks/resend-platform", body, headers, status)


def resend_platform(rs, lock, secret, other_job, worker):
    """With FAY_PLATFORM_PROVIDER=resend, platform tenants send through the operator's Resend account."""
    admin = json.loads(cli("tenant-create", "four.test", "5000000"))["token"]
    tenant = call(admin, "GET", "me")["tenant_id"]
    box = "6f1c2c1e-0000-4000-8000-000000000044"
    sql(f"""INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES('{tenant}','four.test','x',now());
        INSERT INTO mailboxes(tenant_id,mailbox_id,domain,address) VALUES('{tenant}','{box}','four.test','news@four.test')""")
    key = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})["token"]
    state = lambda domain: sql(f"SELECT resend_state FROM domains WHERE domain='{domain}'")
    wait_for(lambda: state("four.test") == "pending")
    with lock:
        [found] = [d for d in rs["domains"].values() if d["name"] == "four.test"]
        assert found["status"] == "pending", found  # FayMail asked Resend to look for the records
        assert rs["auth"] == {"Bearer re_platform_full"} and rs["agents"] == {"FayMail"}, (rs["auth"], rs["agents"])
    [domain] = call(admin, "GET", "admin")["domains"]
    assert domain["resend_id"] == found["id"] and domain["ses_state"] is None, domain
    assert domain["resend_records"] == [
        {"type": "TXT", "name": "resend._domainkey.four.test", "value": "p=FOUR", "priority": None},
        {"type": "MX", "name": "send.four.test", "value": "feedback-smtp.eu-west-1.amazonses.com", "priority": 10},
        {"type": "TXT", "name": "send.four.test", "value": "v=spf1 include:amazonses.com ~all", "priority": None}], domain
    submit(key, "platform", 409, "sending_domain_pending")
    with lock:
        found["status"] = "verified"
    sql("UPDATE domains SET resend_checked_at=now()-interval '1 hour' WHERE domain='four.test'")
    wait_for(lambda: state("four.test") == "verified")
    job = submit(key, "platform")
    settled(key, job, "accepted")
    [copy] = received(job)
    assert (copy["host"], copy["login"]) == ("smtp.resend.com", ["resend", "re_platform_send"]), copy
    assert f"<{job}@four.test>" in copy["raw"] and "X-SES-" not in copy["raw"], copy["raw"]
    print("PASS platform Resend domain, its records, readiness and the platform relay with the sending key")
    pace(key, worker)

    platform_hook(secret, "delivered", job, key=b"wrong key 123456", status=401)
    assert platform_hook(secret, "delivered", job)["matched"]
    assert call(key, "GET", "send/" + job)["recipients"][0]["delivery"] == "delivered"
    # A tenant with its own provider is not reached through the platform webhook.
    assert not platform_hook(secret, "delivered", other_job)["matched"]
    assert platform_hook(secret, "bounced", job, bounce={"type": "Permanent", "message": "No such user"})["matched"]
    assert sql(f"SELECT reason FROM suppressions WHERE tenant_id='{tenant}' AND address='{USER}'") == "bounced"
    sql(f"DELETE FROM suppressions WHERE tenant_id='{tenant}'")
    print("PASS platform Resend events are signed, found by Message-ID and kept to platform tenants")

    with lock:
        rs["throttle"] = 2
    sql(f"INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES('{tenant}','slow.test','x',now())")
    wait_for(lambda: state("slow.test") == "pending")
    with lock:
        assert rs["throttled"] == 2, rs["throttled"]
    print("PASS Resend's 429 pauses the domain sync, which carries on after Retry-After")

    platform_key = json.loads(cli("platform-key"))["token"]
    def configure(body, status=200):
        req = urllib.request.Request(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/platform/settings", method="PUT",
            data=json.dumps(body).encode(), headers={"Authorization": "Bearer " + platform_key, "Content-Type": "application/json"})
        try:
            res = urllib.request.urlopen(req, timeout=10)
        except urllib.error.HTTPError as e:
            res = e
        assert res.status == status, (res.status, res.read())
        return json.loads(res.read())
    sql("UPDATE platform_settings SET hold_bounce_percent=NULL, hold_complaint_percent=NULL")
    assert configure({"trial_days": 10}, 409)["error"] == "holds_required_with_resend"
    configure({"hold_bounce_percent": 5})
    assert configure({"hold_bounce_percent": None}, 409)["error"] == "holds_required_with_resend"
    configure({"hold_complaint_percent": 0.1, "hold_bounce_percent": None})
    print("PASS on Resend, platform settings cannot leave both sending holds off")
    sql("UPDATE platform_settings SET alert_email='ops@ops.test'")
    with lock:
        rs["refuse"].add("full.test")
    sql(f"INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES('{tenant}','full.test','x',now())")
    wait_for(lambda: state("full.test") == "refused")
    alerts = lambda: sql("SELECT count(*) FROM sends WHERE recipients=ARRAY['ops@ops.test']")
    wait_for(lambda: alerts() == "1")
    # The text leaves the database once the provider has it, so read the copy it received.
    alert = sql("SELECT send_id FROM sends WHERE recipients=ARRAY['ops@ops.test']")
    wait_for(lambda: received(alert))
    text = received(alert)[0]["raw"].replace("=\r\n", "").replace("\r\n", " ")
    assert "full.test" in text and "domain limit" in text and "domains included in your plan" in text, text
    [refused] = [d for d in call(admin, "GET", "admin")["domains"] if d["domain"] == "full.test"]
    assert refused["resend_records"] is None and refused["resend_id"] is None, refused
    # Retried hourly without telling the operator again.
    sql("UPDATE domains SET resend_checked_at=now()-interval '2 hours' WHERE domain='full.test'")
    wait_for(lambda: sql("SELECT resend_checked_at>now()-interval '1 minute' FROM domains WHERE domain='full.test'") == "t")
    assert state("full.test") == "refused" and alerts() == "1"
    with lock:
        rs["refuse"].clear()
    sql("UPDATE domains SET resend_checked_at=now()-interval '2 hours' WHERE domain='full.test'")
    wait_for(lambda: state("full.test") == "pending")
    print("PASS a domain Resend refuses waits, tells the operator once and is added once there is room")

    with lock:
        taken = {"id": str(uuid.uuid4()), "name": "taken.test", "status": "verified", "records": []}
        crashed = {"id": str(uuid.uuid4()), "name": "crash.test", "status": "not_started", "records": []}
        rs["domains"].update({taken["id"]: taken, crashed["id"]: crashed})
    sql(f"""INSERT INTO domains(tenant_id,domain,challenge,verified_at,resend_state) VALUES
        ('{tenant}','taken.test','x',now(),NULL), ('{tenant}','crash.test','x',now(),'creating')""")
    wait_for(lambda: (state("taken.test"), state("crash.test")) == ("conflict", "pending"))
    assert sql("SELECT resend_id FROM domains WHERE domain='crash.test'") == crashed["id"]
    sql("DELETE FROM domains WHERE domain IN ('taken.test','slow.test','crash.test')")
    wait_for(lambda: sql("SELECT count(*) FROM resend_cleanup") == "0")
    with lock:
        names = {d["name"] for d in rs["domains"].values()}
        assert "taken.test" in names and not {"slow.test", "crash.test"} & names, names
        assert ("DELETE", f"/domains/{taken['id']}") not in rs["calls"]
    print("PASS a Resend domain outside FayMail is never used or removed; an unrecorded create is adopted; deleted domains leave Resend")


class Worker:
    def start(self):
        self.proc = sp.Popen([BIN, "send-worker"])

    def kill(self):
        self.proc.kill()
        self.proc.wait()


def laboratory():
    """The relay's files and the fake provider, in the current directory."""
    for item in ["relay", "compose.relay.yaml"]:
        shutil.copy(ROOT / item, item)
    certificates()
    shutil.copy(ROOT / "tests/provider.py", LAB)
    accounts = [["smtp.resend.com", "resend", "key-one"], ["smtp.resend.com", "resend", "key-two"],
                [SES, "AKIASYNTHETIC", "ses/pass+1="], [SES, "AKIAPLATFORM", "platform/pass+1="],
                ["smtp.resend.com", "resend", "re_platform_send"]]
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


def checks():
    laboratory()
    Path("platform-smtp.json").write_text(json.dumps({"username": "AKIAPLATFORM", "password": "platform/pass+1="}))
    Path("platform-keys.json").write_text(json.dumps({"access_key_id": "AKIAKEYS", "secret_access_key": "synthetic"}))
    os.environ.update(FAY_PLATFORM_SES_REGION="us-west-2", FAY_PLATFORM_SES_CONFIGURATION_SET=PLATFORM_SET,
                      FAY_PLATFORM_SES_TOPIC_ARN=PLATFORM_TOPIC,
                      FAY_PLATFORM_SES_SMTP_FILE=str(Path("platform-smtp.json").resolve()),
                      FAY_PLATFORM_SES_KEYS_FILE=str(Path("platform-keys.json").resolve()))
    cli("migrate")
    worker = Worker()
    with fake_sns() as (proxy, paths), fake_ses() as (endpoint, ses, lock), fake_resend() as (resend_api, rs, rlock):
        os.environ["FAY_PUBLIC_URL"] = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}"
        env = dict(os.environ, HTTPS_PROXY=proxy, SSL_CERT_FILE=str((LAB / "ca.pem").resolve()),
                   FAY_PLATFORM_SES_ENDPOINT=endpoint, FAY_SES_SYNC_SECONDS="1", FAY_SES_STATUS_SECONDS="1")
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
            alice, other_job = exercise(worker, paths, ses, lock)
            api.terminate()
            api.wait()
            # The same server moves its platform sending to Resend.
            for name in [n for n in os.environ if n.startswith("FAY_PLATFORM_SES_")]:
                del os.environ[name]
            secret = "whsec_" + base64.b64encode(os.urandom(24)).decode()
            for name, value in [("resend-full", "re_platform_full"), ("resend-send", "re_platform_send"), ("resend-hook", secret)]:
                Path(name).write_text(value + "\n")
                Path(name).chmod(0o600)
            os.environ.update(FAY_PLATFORM_PROVIDER="resend", FAY_PLATFORM_RESEND_REGION="eu-west-1",
                              FAY_PLATFORM_RESEND_KEY_FILE=str(Path("resend-full").resolve()),
                              FAY_PLATFORM_RESEND_SMTP_FILE=str(Path("resend-send").resolve()),
                              FAY_PLATFORM_RESEND_WEBHOOK_SECRET_FILE=str(Path("resend-hook").resolve()))
            Path("resend-full").chmod(0o644)
            refused = sp.run([BIN, "api"], capture_output=True, text=True, timeout=30)
            assert refused.returncode and "chmod 600" in refused.stderr, refused.stderr
            Path("resend-full").chmod(0o600)
            mixed = sp.run([BIN, "api"], env={**os.environ, "FAY_PLATFORM_SES_REGION": "us-west-2"}, capture_output=True, text=True, timeout=30)
            assert mixed.returncode and "remove FAY_PLATFORM_SES_REGION" in mixed.stderr, mixed.stderr
            print("PASS the Resend key file must be private, and one platform provider is set at a time")
            relay("apply")
            assert sql("SELECT provider||','||region||','||coalesce(configuration_set,'-') FROM platform_relay") == "resend,eu-west-1,-"
            api = sp.Popen([BIN, "api"], env=dict(os.environ, FAY_PLATFORM_RESEND_ENDPOINT=resend_api,
                                                  FAY_RESEND_SYNC_SECONDS="1", FAY_SYSTEM_SEND_KEY=alice))
            wait_for(up)
            resend_platform(rs, rlock, secret, other_job, worker)
        except BaseException:
            sp.run(["./relay", "logs", "--tail", "60"])
            raise
        finally:
            relay("down", "-v")
            worker.kill()
            api.terminate()
            api.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
