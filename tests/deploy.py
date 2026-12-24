"""The production deployment from a clean checkout, with both database setups and with the operator's own proxy and Maddy.

Everything runs in disposable containers on free loopback ports. Certificates
come from Caddy's local authority. Sender checks need working DNS only with
the operator's own Maddy.
"""
import base64
import http.client
import imaplib
import json
import os
from pathlib import Path
import secrets
import shutil
import smtplib
import socket
import ssl
import subprocess as sp
import sys
import tempfile
import time

from foundation import ROOT, port
from transport import wait_for

HOST, IMAGE = "mail.fay.test", "faymail:test"
ALICE = "alice@one.test"


def deploy(*args, ok=True, **options):
    result = sp.run(["./deploy", *args], stdout=sp.PIPE, stderr=sp.STDOUT, text=True, timeout=300, **options)
    assert (result.returncode == 0) == ok, (args, result.returncode, result.stdout[-3000:])
    return result.stdout


RESOLVER = """
import socket
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.bind(("127.0.0.1", 53))
while True:
    asked, client = sock.recvfrom(1500)
    end = 12
    while asked[end]:
        end += asked[end] + 1
    # The question comes back with "no such name".
    sock.sendto(asked[:2] + b"\\x81\\x83\\0\\1" + bytes(6) + asked[12:end + 5], client)
"""


def local_dns():
    """The answers real DNS has for .test names, without a network that may be slow."""
    # Outside the installation, whose files these suites delete and replace.
    local_dns.files = tempfile.TemporaryDirectory(prefix="fay-dns-")
    files = Path(local_dns.files.name)
    files.chmod(0o755)
    (files / "resolver.py").write_text(RESOLVER)
    (files / "dns.yaml").write_text(json.dumps({"services": {
        # Otherwise it restarts until Caddy has a certificate, and the resolver cannot join it.
        "maddy": {"dns": ["127.0.0.1"], "entrypoint": ["/bin/sh", "-c", 'until [ -s "$$FAY_TLS_CERT" ] && [ -s "$$FAY_TLS_KEY" ]; do sleep 0.2; done; '
                                                       "exec /bin/maddy -config /config/maddy.conf run"]},
        "dns": {"profiles": ["edge"], "image": "python:3.12-slim-bookworm", "init": True, "network_mode": "service:maddy",
                "command": ["python", "/resolver.py"], "volumes": [f"{files}/resolver.py:/resolver.py:ro"]}}}))
    with open(".env", "a") as env:
        # Real DNS says that .test domains do not exist, so sends to them would be refused.
        env.write(f"FAY_COMPOSE_OVERRIDE={files}/dns.yaml\nFAY_CHECK_RECIPIENT_DOMAINS=off\n")


def container(service):
    return deploy("compose", "ps", "-q", service).split()[-1]


class Site:
    certs = ".local/caddy"

    def __init__(self):
        self.ports = {name: port() for name in ("api", "db", "smtp", "http", "https")}
        os.environ.update(
            FAY_PROJECT=f"faydeploy{os.getpid()}", FAY_RELAY_PROJECT=f"faydeployrelay{os.getpid()}", FAY_IMAGE=IMAGE,
            FAY_API_PORT=str(self.ports["api"]), FAY_DB_PORT=str(self.ports["db"]),
            FAY_SMTP_PORT=f"127.0.0.1:{self.ports['smtp']}", FAY_CERT_ISSUER="local",
            FAY_CADDY_OPTIONS=f"local_certs\nskip_install_trust\nhttp_port {self.ports['http']}\nhttps_port {self.ports['https']}")

    def tls(self):
        return ssl.create_default_context(cafile=self.certs + "/caddy/pki/authorities/local/root.crt")

    def request(self, method, path, key=None, body=None, headers=None):
        """Through Caddy, with certificate checks for the public hostname."""
        conn = http.client.HTTPSConnection(HOST, context=self.tls(), timeout=20)
        conn.sock = self.tls().wrap_socket(socket.create_connection(("127.0.0.1", self.ports["https"]), 10), server_hostname=HOST)
        sent = {"Content-Type": "application/json", "Host": HOST, **(headers or {})}
        if key:
            sent["Authorization"] = "Bearer " + key
        conn.request(method, path, json.dumps(body) if body is not None else None, sent)
        response = conn.getresponse()
        return response.status, response.headers, response.read()

    def call(self, key, method, path, body=None, status=200, **headers):
        got, _, data = self.request(method, "/v1/" + path, key, body, headers)
        assert got == status, (path, got, data)
        return json.loads(data)

    def up(self):
        deploy("up")

        def ready():
            try:
                return self.request("GET", "/healthz")[0] == 200 and self.smtp().quit()
            except (OSError, smtplib.SMTPException):
                return False
        wait_for(ready, 60)

    def smtp(self):
        client = smtplib.SMTP("127.0.0.1", self.ports["smtp"], local_hostname="sender.outside.test", timeout=20)
        client.ehlo()
        client._host = HOST  # The name checked against the certificate.
        client.starttls(context=self.tls())
        client.ehlo()
        return client

    def send(self, subject):
        with self.smtp() as client:
            # A null sender, as bounces use, has no domain to look up.
            client.sendmail("", [ALICE], f"From: robot@outside.test\r\nSubject: {subject}\r\n\r\nhello\r\n")

    def sync(self, key, cursor="0"):
        return self.call(key, "POST", "mail/sync", {"last_email_id": cursor, "limit": 50})["emails"]


def smtp_login(site, number, password, starttls):
    """Sign in for sending, checking the certificate for the public name."""
    if starttls:
        client = smtplib.SMTP(timeout=10)
        client._host = HOST
        client.connect("127.0.0.1", number)
        client.ehlo("app.test")
        assert "auth" not in client.esmtp_features
        client.starttls(context=site.tls())
    else:
        client = smtplib.SMTP_SSL(timeout=10, context=site.tls())
        client._host = HOST
        client.sock = site.tls().wrap_socket(socket.create_connection(("127.0.0.1", number), 10),
                                             server_hostname=HOST)
        client.file = None
        assert client.getreply()[0] == 220
    client.ehlo("app.test")
    client.login(ALICE, password)
    client.quit()


def imap_count(site, number, password):
    """Messages in the inbox, over TLS with a check of the certificate for the public name."""
    class Imap(imaplib.IMAP4_SSL):
        def _create_socket(self, timeout):
            sock = socket.create_connection(("127.0.0.1", number), timeout)
            return site.tls().wrap_socket(sock, server_hostname=HOST)

    def ready():
        try:
            return Imap(HOST, number, timeout=10).logout()
        except (OSError, ssl.SSLError, imaplib.IMAP4.error):
            return False
    wait_for(ready, 90)
    client = Imap(HOST, number, timeout=10)
    client.login(ALICE, password)
    [count] = client.select("INBOX")[1]
    client.logout()
    return count


def external_database(number):
    name, secret = f"faydeploydb{os.getpid()}", secrets.token_hex(16)
    sp.run(["docker", "run", "-d", "--rm", "--name", name, "-p", f"127.0.0.1:{number}:5432",
            "-e", "POSTGRES_PASSWORD=" + secret, "postgres:16-alpine"], check=True, stdout=sp.DEVNULL)
    wait_for(lambda: not sp.call(["docker", "exec", name, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"], stdout=sp.DEVNULL))
    sql = f"CREATE ROLE owner LOGIN PASSWORD '{secret}'; CREATE ROLE app LOGIN PASSWORD '{secret}'; CREATE DATABASE faymail OWNER owner;"
    for line in sql.split("; "):
        sp.run(["docker", "exec", name, "psql", "-U", "postgres", "-v", "ON_ERROR_STOP=1", "-c", line], check=True, stdout=sp.DEVNULL)
    base = f"127.0.0.1:{number}/faymail"
    Path(".env").write_text(f"DATABASE_URL=postgres://app:{secret}@{base}\nMIGRATION_DATABASE_URL=postgres://owner:{secret}@{base}\n"
                            f"FAY_MASTER_KEY={secrets.token_hex(32)}\nFAY_HOSTNAME={HOST}\n"
                            # Maddy signs its findings with its own name, not this one.
                            "FAY_MX_HOST=mx.fay.test\n")
    return name


def owner_sql(query):
    return deploy("compose", "run", "--rm", "-T", "--no-deps", "pgtools", "sh", "-c",
                  f'psql -XAtq "$MIGRATION_DATABASE_URL" -c "{query}"').strip()


def restore_drill(site, admin, reader, sender, database):
    site.call(admin, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})
    job = site.call(sender, "POST", "send", {"to": ["buyer@outside.test"], "subject": "Once", "text": "hi"}, 202, **{"Idempotency-Key": "one"})
    before = site.sync(reader)
    raw = site.request("GET", f"/v1/mail/{before[0]['id']}/raw", reader)[2]
    backup = deploy("backup").split()[-1]
    assert oct(Path(backup).stat().st_mode)[-3:] == "700"
    assert Path(".env").read_text().split("FAY_MASTER_KEY=")[1][:64].encode() not in b"".join(p.read_bytes() for p in Path(backup).iterdir())
    deploy("restore", backup, ok=False)
    # Mail that arrives after the backup is lost, but its number must not return.
    site.send("After the backup")
    wait_for(lambda: len(site.sync(reader)) == len(before) + 1)
    newest = site.sync(reader)[-1]["id"]
    # The bundled Maddy's own findings, not a header the sender wrote.
    checked = site.call(reader, "GET", "mail/" + newest)["authentication"]
    assert checked and checked["dmarc"] != "pass" and checked["spf"], checked

    deploy("compose", "down", "-v", "--remove-orphans")
    shutil.rmtree(".local")
    if database:
        sp.run(["docker", "exec", database, "psql", "-U", "postgres", "-c", "DROP DATABASE faymail WITH (FORCE)",
                "-c", "CREATE DATABASE faymail OWNER owner"], check=True, stdout=sp.DEVNULL)
    damaged = Path(backup + "-damaged")
    shutil.copytree(backup, damaged)
    with (damaged / "database.dump").open("ab") as f:
        f.write(b"x")
    assert "damaged" in deploy("restore", str(damaged), ok=False)
    print(deploy("restore", backup).strip().splitlines()[-2])
    site.up()
    assert site.sync(reader) == before
    assert site.request("GET", f"/v1/mail/{before[0]['id']}/raw", reader)[2] == raw
    state = site.call(sender, "GET", "send/" + job["id"])
    assert (state["status"], state["error"]) == ("unknown", "restored_from_backup"), state
    site.send("After the restore")
    wait_for(lambda: site.sync(reader, newest))
    assert [m["subject"] for m in site.sync(reader, newest)] == ["After the restore"]
    print("PASS backup, refused unsafe restores, full restore, no repeated send and no skipped mail")

    assert "Verified" in deploy("verify")
    message = next(Path(".local/objects").rglob("*.eml"))
    good = message.read_bytes()
    message.write_bytes(good[:-1] + b"X")
    assert "missing or damaged" in deploy("verify", ok=False)
    message.write_bytes(good)
    print("PASS damaged messages are found")


def retention(site, sender):
    """Old finished sends go. Unknown, recent and unfinished ones stay."""
    # The largest attachment also has to pass the proxy's body limit.
    large = {"name": "a.bin", "content": base64.b64encode(os.urandom(10 * 1024 * 1024)).decode()}
    body = {"to": ["buyer@outside.test"], "subject": "Large", "text": "hi", "attachments": [large]}
    job = site.call(sender, "POST", "send", body, 202, **{"Idempotency-Key": "large"})["id"]
    owner_sql(f"UPDATE sends SET status='failed',content=NULL WHERE send_id='{job}'")
    kept = {}
    for state, age in [("accepted", 91), ("failed", 91), ("accepted", 89), ("unknown", 400), ("queued", 400)]:
        job = site.call(sender, "POST", "send", {"to": ["buyer@outside.test"], "subject": state, "text": "hi"},
                        202, **{"Idempotency-Key": f"{state}-{age}"})["id"]
        owner_sql(f"UPDATE sends SET status='{state}',updated_at=now()-interval '{age} days' WHERE send_id='{job}'")
        owner_sql("INSERT INTO send_events SELECT tenant_id,'ses',send_id::text,recipients[1],send_id,'sent',now() "
                  f"FROM sends WHERE send_id='{job}'")
        kept[job] = age != 91
    assert "Removed 2 sends" in deploy("cleanup")
    left = {s["id"] for s in site.call(sender, "GET", "send")["sends"]}
    assert all((job in left) == keep for job, keep in kept.items()), (kept, left)
    print("PASS retention removes only old finished sends")


def checkout():
    for item in sp.check_output(["git", "ls-files", "-co", "--exclude-standard"], cwd=ROOT, text=True).splitlines():
        if (ROOT / item).is_file():
            Path(item).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / item, item)


def own_edge():
    """FayMail beside a proxy and a Maddy that it does not manage, after moving away from the bundled ones."""
    site = Site()
    checkout()
    names = {kind: f"fayown{kind}{os.getpid()}" for kind in ("net", "proxy", "maddy")}
    user = f"{os.getuid()}:{os.getgid()}"

    def run(kind, *args):
        sp.run(["docker", "run", "-d", "--name", names[kind], "--network", names["net"], "--user", user, *args], check=True, stdout=sp.DEVNULL)

    def running():
        return set(deploy("compose", "ps", "--services").split())
    try:
        deploy("init", HOST)
        site.up()
        admin = json.loads(deploy("tenant-create", "One", "5000000").splitlines()[-1])["token"]
        site.call(admin, "POST", "admin/domains", {"domain": "one.test"})
        owner_sql("UPDATE domains SET verified_at=now()")
        box = site.call(admin, "POST", "admin/mailboxes", {"address": ALICE})["mailbox_id"]
        reader = site.call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:read"})["token"]
        assert {"caddy", "maddy"} < running()

        sp.run(["docker", "network", "create", names["net"]], check=True, stdout=sp.DEVNULL)
        gateway = sp.check_output(["docker", "network", "inspect", "-f", "{{(index .IPAM.Config 0).Gateway}}", names["net"]], text=True).strip()
        settings = Path(".env").read_text()
        Path(".env").write_text(settings + "FAY_EDGE=yes\n")
        assert "FAY_EDGE must be" in deploy("up", ok=False)
        Path(".env").write_text(settings + f"FAY_EDGE=own\nFAY_API_HOST={gateway}\n")
        for _ in range(2):  # The second run is an upgrade.
            assert "without Caddy and Maddy" in deploy("up")
            assert running() == {"api", "receive", "send-worker", "notify-worker", "maintain", "db"}, running()
        listening = [line.split()[3] for line in sp.check_output(["ss", "-ltnH"], text=True).splitlines()]
        api = f"{gateway}:{site.ports['api']}"
        assert [a for a in listening if a.endswith(f":{site.ports['api']}")] == [api], listening
        assert not [a for a in listening for name in ("smtp", "http", "https") if a.endswith(f":{site.ports[name]}")], listening
        print("PASS the bundled Caddy and Maddy are removed and stay off")

        settings = Path(".env").read_text()
        Path(".env").write_text(settings + "FAY_COMPOSE_OVERRIDE=limits.yaml\n")
        assert "names a missing file" in deploy("up", ok=False)
        Path("limits.yaml").write_text("services:\n  api: {mem_limit: 300m}\n  receive: {mem_limit: 200m}\n")
        deploy("up")
        limits = {s: json.loads(sp.check_output(["docker", "inspect", container(s)]))[0]["HostConfig"]["Memory"] for s in ("api", "receive", "maintain")}
        assert limits == {"api": 300 << 20, "receive": 200 << 20, "maintain": 0}, limits
        print("PASS the operator's Compose file applies on every ./deploy up")

        settings = Path(".env").read_text()
        Path(".env").write_text(settings + "FAY_PLATFORM_RESEND_KEY_FILE=keys/resend\n")
        assert "must name a file under .local" in deploy("up", ok=False)
        Path(".env").write_text(settings + "FAY_PLATFORM_RESEND_KEY_FILE=.local/platform-resend/key\n")
        assert "names a missing file" in deploy("up", ok=False)
        Path(".local/platform-resend").mkdir(parents=True)
        Path(".local/platform-resend/key").write_text("re_synthetic\n")
        Path(".local/platform-resend/key").chmod(0o640)
        assert "chmod 600 .local/platform-resend/key" in deploy("up", ok=False)
        Path(".env").write_text(settings)
        print("PASS ./deploy refuses Resend key files outside .local or readable by others")

        site.certs = "own"
        Path("own").mkdir()
        Path("own.Caddyfile").write_text("{\n\tadmin off\n\tlocal_certs\n\tskip_install_trust\n}\n"
                                         f"{HOST} {{\n\trequest_body {{\n\t\tmax_size 18MB\n\t}}\n\treverse_proxy {api}\n}}\n")
        here = os.getcwd()
        run("proxy", "-p", f"127.0.0.1:{site.ports['https']}:443", "--tmpfs", f"/config:uid={os.getuid()}",
            "-v", f"{here}/own.Caddyfile:/etc/caddy/Caddyfile:ro", "-v", f"{here}/own:/data", "caddy:2.11.9-alpine")

        def proxied():
            try:
                return site.request("GET", "/healthz")[0] == 200
            except OSError:
                return False
        wait_for(proxied, 60)
        assert site.call(admin, "GET", "admin")["mailboxes"][0]["address"] == ALICE
        cert = f"/certs/caddy/certificates/local/{HOST}/{HOST}"
        run("maddy", "-p", f"127.0.0.1:{site.ports['smtp']}:25", "--entrypoint", "/bin/maddy",
            "-e", "FAY_HOSTNAME=" + HOST, "-e", f"FAY_TLS_CERT={cert}.crt", "-e", f"FAY_TLS_KEY={cert}.key",
            "--tmpfs", f"/run/maddy:uid={os.getuid()},mode=0700", "--tmpfs", f"/queue:uid={os.getuid()},mode=0700",
            "-v", f"{here}/config/maddy.prod.conf:/config/maddy.conf:ro", "-v", f"{here}/own:/certs:ro",
            "-v", f"{here}/.local/sockets:/sockets", "-v", f"{here}/.local/routes:/routes:ro",
            "foxcpp/maddy:0.9.8", "-config", "/config/maddy.conf", "run")

        def accepted(address=ALICE):
            try:
                with site.smtp() as client:
                    client.mail("")
                    return client.rcpt(address)[0] == 250
            except (OSError, smtplib.SMTPException):
                return False
        wait_for(accepted, 120)
        assert not accepted("missing@one.test")
        site.send("Through another Maddy")
        wait_for(lambda: site.sync(reader), 40)
        # The receiver replaces its socket, and the other Maddy must find the new one.
        deploy("compose", "restart", "receive")
        site.send("After a restart")
        wait_for(lambda: len(site.sync(reader)) == 2, 150)
        print("PASS mail and API through a separate Maddy and proxy")

        settings = Path(".env").read_text()
        Path(".env").write_text(settings + "FAY_ACCESS=api,imap\n")
        assert "needs FAY_IMAP_TLS_CERT" in deploy("up", ok=False)
        Path(".local/tls").mkdir()
        for kind in ("crt", "key"):
            shutil.copy(f"own/caddy/certificates/local/{HOST}/{HOST}.{kind}", f".local/tls/mail.{kind}")
        number = port()
        Path(".env").write_text(settings + f"FAY_ACCESS=api,imap\nFAY_IMAP_PORT={number}\n"
                                "FAY_SMTP_ADDR=off\nFAY_SUBMISSION_ADDR=off\n"
                                "FAY_IMAP_TLS_CERT=.local/tls/mail.crt\nFAY_IMAP_TLS_KEY=.local/tls/mail.key\n")
        deploy("up")
        site.call(admin, "PUT", "admin/mailboxes/" + box, {"active": True, "imap": True})
        password = site.call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:imap"})["token"]
        assert imap_count(site, number, password) == b"2"
        Path(".env").write_text(settings)
        deploy("up")
        assert "imap" not in running() and "api" in running()
        print("PASS IMAP with the operator's certificate, and its removal when switched off")

        def direct(**headers):
            conn = http.client.HTTPConnection(gateway, site.ports["api"], timeout=10)
            conn.request("GET", "/v1/me", headers=headers)
            return conn.getresponse().status
        assert 429 in (direct() for _ in range(700))
        # The proxy's other clients keep their own allowance.
        assert direct(**{"X-Forwarded-For": "198.51.100.7"}) == 401
        print("PASS callers on the private network cannot avoid the request limit")
    except BaseException:
        print(sp.run(["./deploy", "compose", "logs", "--tail", "25"], capture_output=True, text=True).stdout[-6000:])
        for kind in ("proxy", "maddy"):
            print(sp.run(["docker", "logs", "--tail", "20", names[kind]], stdout=sp.PIPE, stderr=sp.STDOUT, text=True).stdout)
        raise
    finally:
        sp.run(["docker", "rm", "-fv", names["proxy"], names["maddy"]], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        sp.run(["./deploy", "compose", "down", "-v", "--remove-orphans"], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        sp.run(["docker", "network", "rm", names["net"]], stdout=sp.DEVNULL, stderr=sp.DEVNULL)


def checks(database):
    site = Site()
    checkout()
    name = external_database(site.ports["db"]) if database else None
    try:
        if not database:
            deploy("init", HOST)
            deploy("init", HOST, ok=False)
        else:
            # IMAP on its real, privileged port proves the capability setup.
            with open(".env", "a") as env:
                env.write("FAY_ACCESS=api,imap\n")
        local_dns()
        site.up()
        admin = json.loads(deploy("tenant-create", "One", "5000000").splitlines()[-1])
        key = admin["token"]
        site.call(key, "POST", "admin/domains", {"domain": "one.test"})
        owner_sql("UPDATE domains SET verified_at=now()")  # one.test cannot have a DNS record.
        box = site.call(key, "POST", "admin/mailboxes", {"address": ALICE})["mailbox_id"]
        reader, sender = (site.call(key, "POST", "admin/keys", {"mailbox_id": box, "scope": scope})["token"]
                          for scope in ("mail:read", "mail:send"))
        status, headers, body = site.request("GET", "/")
        assert status == 200 and b"<title>FayMail" in body and "max-age" in headers["Strict-Transport-Security"]
        print("PASS clean installation, dashboard and API over verified HTTPS")

        wait_for(lambda: ALICE in Path(".local/routes/recipients").read_text(), 90)

        def accepted():
            with site.smtp() as client:
                client.mail("")
                return client.rcpt(ALICE)[0] == 250
        wait_for(accepted, 60)
        site.send("First")
        wait_for(lambda: site.sync(reader), 40)
        with site.smtp() as client:
            client.mail("")
            assert client.rcpt("missing@one.test")[0] == 550
            assert client.rcpt("someone@outside.test")[0] == 550
        with site.smtp() as client:
            # This reserved domain has no mail server, so it cannot be a real sender.
            code = client.mail("forged@outside.test")[0]
            code = client.rcpt(ALICE)[0] if code == 250 else code
            code = client.data("Subject: forged\r\n\r\nx\r\n")[0] if code == 250 else code
            assert code >= 400, code
        assert len(site.sync(reader)) == 1
        print("PASS new mailbox without operator help, STARTTLS delivery, no relaying, unusable sender refused")

        env = dict(os.environ, FAYMAIL_URL=f"http://127.0.0.1:{site.ports['api']}", FAYMAIL_KEY=reader)
        run = [sys.executable, "examples/sync.py"]
        assert "First" in sp.check_output(run, env=env, text=True)
        assert sp.check_output(run, env=env, text=True) == ""

        for service, private in [("api", "MIGRATION_DATABASE_URL"), ("send-worker", "FAY_MASTER_KEY"), ("receive", "FAY_MASTER_KEY")]:
            found = json.loads(sp.check_output(["docker", "inspect", container(service)]))[0]
            assert private not in json.dumps(found["Config"]["Env"]), service
            assert found["HostConfig"]["ReadonlyRootfs"] and found["Config"]["User"] != "0:0"
        listening = sp.check_output(["ss", "-ltnH"], text=True)
        for number in (site.ports["api"], site.ports["db"]):
            hosts = [line.split()[3] for line in listening.splitlines() if line.split()[3].endswith(f":{number}")]
            assert hosts == [f"127.0.0.1:{number}"], hosts
        started = time.monotonic()
        deploy("compose", "stop", "send-worker", "api")
        assert time.monotonic() - started < 20
        deploy("compose", "up", "-d", "--wait", "api")
        deploy("compose", "up", "-d", "send-worker")
        print("PASS least privilege, loopback-only services and clean shutdown")

        if database:
            site.call(key, "PUT", "admin/mailboxes/" + box, {"active": True, "imap": True})
            password = site.call(key, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:imap"})["token"]
            assert site.call(key, "GET", "admin")["access"]["imap"] == {
                "host": HOST, "port": 993, "tls": True, "smtp": {"tls_port": 465, "starttls_port": 587}}

            assert imap_count(site, 993, password) == b"1"
            found = json.loads(sp.check_output(["docker", "inspect", container("imap")]))[0]
            assert [c.removeprefix("CAP_") for c in found["HostConfig"]["CapAdd"]] == ["NET_BIND_SERVICE"] and found["HostConfig"]["ReadonlyRootfs"]
            assert found["Config"]["User"] != "0:0" and "MIGRATION_DATABASE_URL" not in json.dumps(found["Config"]["Env"])
            smtp_login(site, 465, password, starttls=False)
            smtp_login(site, 587, password, starttls=True)
            print("PASS IMAP on 993 and sending on 465 and 587 with Caddy's certificate, as an unprivileged user")
        else:
            assert deploy("compose", "ps", "-q", "imap").strip() == ""
            print("PASS no IMAP service unless FAY_ACCESS offers it")

        restore_drill(site, key, reader, sender, name)
        # No worker may pick up the synthetic queued send.
        deploy("compose", "stop", "send-worker")
        retention(site, sender)

        other = json.loads(deploy("tenant-create", "Two", "5000000").splitlines()[-1])["token"]
        site.call(other, "POST", "mailboxes/" + box + "/access", {"scope": "mail:read"}, 404)
        assert site.call(other, "GET", "admin")["mailboxes"] == []
        for path in ("mail", "send"):
            site.call(other, "GET", path, status=403)
        print("PASS tenants stay separate after a restore")

        # The client cannot choose its own address to escape the limit. The
        # limit counts per fixed minute, so a run that crosses into a new
        # minute keeps going until that minute's count runs out too.
        end, n, status = time.time() + 180, 0, None
        while time.time() < end:
            status, headers, _ = site.request("GET", "/v1/me", headers={"X-Forwarded-For": f"198.51.100.{n % 250}"})
            n += 1
            if status == 429:
                break
        assert status == 429 and int(headers["Retry-After"]) <= 61
        print("PASS request limit per client address")
    except BaseException:
        print(sp.run(["./deploy", "compose", "logs", "--tail", "25"], capture_output=True, text=True).stdout[-9000:])
        raise
    finally:
        sp.run(["./deploy", "compose", "down", "-v", "--remove-orphans"], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        if name:
            sp.run(["docker", "stop", name], stdout=sp.DEVNULL)


if __name__ == "__main__":
    # CI builds the image beforehand with its layer cache.
    built = os.environ.get("FAY_TEST_IMAGE_BUILT")
    for var in list(os.environ):
        if var.startswith(("FAY_", "PG", "COMPOSE_", "S3_")) or var in ("DATABASE_URL", "MIGRATION_DATABASE_URL"):
            del os.environ[var]
    if not built:
        sp.run(["docker", "build", "-q", "-t", IMAGE, "."], cwd=ROOT, check=True)
    # Optionally name one mode.
    modes = {"local": "local PostgreSQL 17", "external": "external PostgreSQL 16", "own": "separate proxy and Maddy"}
    try:
        for mode in sys.argv[1:] or modes:
            print("--", modes[mode])
            with tempfile.TemporaryDirectory(prefix="fay-deploy-") as tmp:
                os.chdir(tmp)
                own_edge() if mode == "own" else checks(mode == "external")
                os.chdir(ROOT)
    finally:
        # The build cache keeps the layers, so the next build is still quick.
        if not built:
            sp.run(["docker", "image", "rm", IMAGE], stdout=sp.DEVNULL)
