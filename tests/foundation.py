"""Run against disposable Compose and standalone PostgreSQL instances only."""
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess as sp
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/debug/faymail"


_issued = set()


def port():
    """A free loopback port, never one handed out before in this run: the
    kernel may offer a just-closed port again before its server binds it."""
    while True:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            found = s.getsockname()[1]
        if found not in _issued:
            _issued.add(found)
            return found


def cli(*args):
    return sp.check_output([BIN, *args], text=True)


def call(key, method, path, body=None, status=200, headers=None):
    req = urllib.request.Request(
        f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/v1/{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": "Bearer " + key, "Content-Type": "application/json", **(headers or {})},
    )
    try:
        res = urllib.request.urlopen(req, timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    assert res.status == status, (path, res.status, status)
    assert res.headers["Cache-Control"] == "no-store"
    return json.load(res)


def owner_sql(query):
    [url] = [line.split("=", 1)[1] for line in Path(".env").read_text().splitlines() if line.startswith("MIGRATION_DATABASE_URL=")]
    return sp.run(["docker", "run", "--rm", "--network", "host", "postgres:16-alpine", "psql", "-qAt", "-v", "ON_ERROR_STOP=1", "-c", query, url],
                  check=True, capture_output=True, text=True).stdout.strip()


def newer_database():
    """This version on a database that a later release has migrated."""
    owner_sql("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES(9999,'future',true,'',0);"
              "ALTER TABLE tenants ADD COLUMN future text;")
    assert "newer FayMail version migrated" in cli("migrate")
    owner_sql("UPDATE schema_support SET oldest=9999")
    refused = sp.run([BIN, "migrate"], capture_output=True, text=True)
    assert refused.returncode and "needs a newer FayMail version" in refused.stderr, refused
    owner_sql("UPDATE schema_support SET oldest=11")
    cli("migrate")
    print("PASS a newer database works until a release says it cannot")


def verify():
    print(cli("migrate").strip())
    assert "newer" not in cli("migrate")
    newer_database()
    first, second = (json.loads(cli("tenant-create", name, "100000")) for name in ("One", "Two"))
    a, b = first["token"], second["token"]
    api = sp.Popen([BIN, "api"])
    try:
        for _ in range(100):
            assert api.poll() is None
            try:
                call(a, "GET", "me")
                break
            except urllib.error.URLError:
                time.sleep(.05)
        call("bad", "GET", "me", status=401)
        call(a.replace(first["tenant_id"], second["tenant_id"]), "GET", "me", status=401)
        call(a, "PUT", "admin/quota", {"quota_bytes": 200000})
        call(a, "PUT", "admin/quota", {"quota_bytes": 0}, 400)
        assert call(b, "GET", "admin")["tenant"]["quota_bytes"] == 100000
        relay = {"provider": "ses", "region": "us-west-2", "username": "fake", "password": "synthetic-password"}
        for bad in ["", "a b", "a\r\nBcc: x@y.test", "x" * 65]:
            call(a, "PUT", "admin/relay", dict(relay, configuration_set=bad), 400)
        call(a, "PUT", "admin/relay", {"provider": "resend", "password": "fake", "configuration_set": "set"}, 400)
        call(a, "PUT", "admin/relay", dict(relay, configuration_set="Mail_set-1"))
        assert call(a, "GET", "admin")["relay"]["configuration_set"] == "Mail_set-1"
        call(a, "PUT", "admin/relay", relay)
        assert call(a, "GET", "admin")["relay"]["configuration_set"] is None
        call(b, "PUT", "admin/relay", {"provider": "resend", "password": "other-fake"})
        assert call(b, "GET", "admin")["relay"]["provider"] == "resend"
        assert "synthetic-password" not in json.dumps(call(a, "GET", "admin"))
        print("PASS tenant quotas and independent relay configuration")

        domain = {"domain": "one.test"}
        mailbox = {"address": "ALICE@One.test", "quota_bytes": 500}
        for key in (a, b):
            claim = call(key, "POST", "admin/domains", domain)
            call(key, "POST", "admin/mailboxes", mailbox, 409)
            path = "admin/domains/one.test/verify"
            call(key, "POST", path, status=409)
            Path("answer").write_text(json.dumps(claim["value"]) + "\n")
            call(key, "POST", path, status=200 if key == a else 409)
        m = call(a, "POST", "admin/mailboxes", mailbox)["mailbox_id"]
        call(b, "POST", "admin/mailboxes", mailbox, 409)
        call(b, "PUT", "admin/mailboxes/" + m, {"active": False}, 404)
        call(a, "PUT", "admin/mailboxes/" + m, {"active": True, "quota_bytes": 2000})
        assert call(a, "GET", "admin")["mailboxes"][0]["quota_bytes"] == 2000
        assert call(b, "GET", "admin")["mailboxes"] == []
        assert Path("answer").read_text().strip('"\n') not in json.dumps(call(a, "GET", "admin"))
        print("PASS TXT ownership, cross-tenant isolation, mailbox quotas")
        cli("routes-db")
        assert Path(".local/routes/ses").read_text() == "alice@one.test\n"
        assert Path(".local/routes/resend").read_text() == ""

        claim = call(b, "POST", "admin/domains", {"domain": "two.test"})
        Path("answer").write_text(json.dumps(claim["value"]) + "\n")
        call(b, "POST", "admin/domains/two.test/verify")
        other = call(b, "POST", "admin/mailboxes", {"address": "bob@two.test"})["mailbox_id"]
        assert len(call(a, "GET", "admin")["mailboxes"]) == 1
        read = {"mailbox_id": m, "scope": "mail:read", "push_register": True}
        send = {"mailbox_id": m, "scope": "mail:send"}
        call(b, "POST", "admin/keys", send, 404)
        call(a, "POST", "admin/keys", dict(send, push_register=True), 400)
        call(a, "POST", "admin/keys", dict(read, from_name="Reader"), 400)
        for bad in ["", " ", "a\r\nBcc: x@y.test", "a\u202eb", "x" * 101]:
            call(a, "POST", "admin/keys", dict(send, from_name=bad), 400)
        r = call(a, "POST", "admin/keys", read)
        s = call(a, "POST", "admin/keys", send)
        assert r["token"] not in json.dumps(call(a, "GET", "admin"))
        access = f"mailboxes/{m}/access"
        call(a, "POST", "admin/keys", {"mailbox_id": m, "scope": "mail:read_send", "push_register": True}, 400)
        both = call(a, "POST", "admin/keys", {"mailbox_id": m, "scope": "mail:read_send"})
        only = call(a, "POST", "admin/keys", {"mailbox_id": m, "scope": "mail:reply"})
        for key, scope in ((r, "mail:read"), (s, "mail:send"), (both, "mail:read_send"), (only, "mail:reply")):
            call(key["token"], "GET", "admin", status=403)
            for want in ["mail:read", "mail:send", "push:register"]:
                ok = want == scope or (want != "push:register" and key in (both, only)) or (want == "push:register" and key == r)
                call(key["token"], "POST", access, {"scope": want}, 200 if ok else 403)
            call(key["token"], "POST", f"mailboxes/{other}/access", {"scope": "mail:read" if key in (both, only) else scope}, 404)
        call(b, "DELETE", "admin/keys/" + s["key_id"], status=404)
        call(a, "DELETE", "admin/keys/" + s["key_id"])
        call(s["token"], "GET", "me", status=401)
        expiring = call(a, "POST", "admin/keys", dict(read, expires_in_seconds=1))
        time.sleep(1.1)
        call(expiring["token"], "GET", "me", status=401)
        call(r["token"], "GET", "me")
        call(a, "PUT", "admin/mailboxes/" + m, {"active": False})
        call(r["token"], "GET", "me", status=401)
        cli("routes-db")
        assert Path(".local/routes/recipients").read_text() == "bob@two.test\n"
        print("PASS grant isolation, expiry, independent revocation and route export")

        call(b, "POST", "admin/mailboxes", {"address": "codes@two.test", "receives": False, "quota_bytes": 10}, 400)
        codes = call(b, "POST", "admin/mailboxes", {"address": "codes@two.test", "receives": False})["mailbox_id"]
        listed = {x["address"]: x["receives"] for x in call(b, "GET", "admin")["mailboxes"]}
        assert listed == {"bob@two.test": True, "codes@two.test": False}, listed
        for scope in ("mail:read", "mail:imap", "mail:read_send", "mail:reply"):
            call(b, "POST", "admin/keys", {"mailbox_id": codes, "scope": scope}, 409)
        call(b, "PUT", "admin/mailboxes/" + codes, {"active": True, "quota_bytes": 1000}, 409)
        call(b, "PUT", "admin/mailboxes/" + codes, {"active": True})
        sender = call(b, "POST", "admin/keys", {"mailbox_id": codes, "scope": "mail:send"})
        call(sender["token"], "POST", f"mailboxes/{codes}/access", {"scope": "mail:send"})
        cli("routes-db")
        assert Path(".local/routes/recipients").read_text() == "bob@two.test\n"
        assert Path(".local/routes/resend").read_text() == "bob@two.test\ncodes@two.test\n"
        assert owner_sql("SELECT count(*) FROM fay_route('codes@two.test')") == "0"
        assert owner_sql("SELECT count(*) FROM fay_route('bob@two.test')") == "1"
        print("PASS send-only addresses send, take only send keys and receive nothing")
    finally:
        api.terminate()
        api.wait()


def zone(records):
    """Make the stand-in for dig answer record lookups from {(type, name): [data]}.

    A name with None fails like an unreachable name server. Ownership checks
    keep reading their answer file."""
    before = Path("dig-short")
    if not before.exists():
        Path("dig").rename(before)
        Path("dig").write_text("""#!/bin/sh
[ "$2" = +short ] && exec "$(dirname "$0")/dig-short" "$@"
status=NOERROR
[ -e "zone/$5 $6 down" ] && status=SERVFAIL
echo ";; ->>HEADER<<- opcode: QUERY, status: $status, id: 1"
cat "zone/$5 $6" 2>/dev/null || true
""")
        Path("dig").chmod(0o700)
    new = Path("zone-new")
    new.mkdir()
    for (kind, name), data in records.items():
        if data is None:
            (new / f"{kind} {name}. down").touch()
        else:
            (new / f"{kind} {name}.").write_text("".join(f"{name}.\t60\tIN\t{kind}\t{x}\n" for x in data))
    shutil.rmtree("zone", ignore_errors=True)
    new.rename("zone")


def run(external, checks=verify):
    with tempfile.TemporaryDirectory(prefix="fay-foundation-") as tmp:
        os.chdir(tmp)
        shutil.copytree(ROOT / "scripts", "scripts")
        shutil.copy(ROOT / "compose.db.yaml", ".")
        # Emulate the dig executable only in this isolated test process.
        Path("dig").write_text('#!/bin/sh\ncase "$6" in _faymail.one.test.|_faymail.two.test.) ;; *) exit 1;; esac\ncat answer\n')
        Path("dig").chmod(0o700)
        Path("answer").touch()
        os.environ["PATH"] = tmp + ":" + os.environ["PATH"]
        os.environ["FAY_API_PORT"] = str(port())
        dbport = str(port())
        name = "fayfoundation" + str(os.getpid())
        if external:
            secret = secrets.token_hex(32)
            sp.run(["docker", "run", "-d", "--rm", "--name", name, "-p", f"127.0.0.1:{dbport}:5432",
                    "-e", "POSTGRES_PASSWORD=" + secret, "postgres:16-alpine"], check=True)
            cleanup = ["docker", "stop", name]
        else:
            os.environ["FAY_DB_PORT"] = dbport
            sp.run(["python3", "scripts/init-local.py"], check=True)
            compose = ["docker", "compose", "-p", name, "-f", "compose.db.yaml"]
            cleanup = compose + ["down", "-v"]
        try:
            if external:
                for _ in range(100):
                    if not sp.call(["docker", "exec", name, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"], stdout=sp.DEVNULL):
                        break
                    time.sleep(.2)
                sp.run(["docker", "exec", "-i", name, "psql", "-U", "postgres", "-v", "ON_ERROR_STOP=1"],
                       input=f"CREATE ROLE restricted LOGIN PASSWORD '{secret}';", text=True, check=True)
                Path(".env").write_text(f"DATABASE_URL=postgres://restricted:{secret}@127.0.0.1:{dbport}/postgres\n"
                                        f"MIGRATION_DATABASE_URL=postgres://postgres:{secret}@127.0.0.1:{dbport}/postgres\n"
                                        f"FAY_MASTER_KEY={secrets.token_hex(32)}\n")
            else:
                sp.run(compose + ["up", "-d", "--wait"], check=True)
            checks()
        finally:
            sp.run(cleanup, check=True)
            os.chdir(ROOT)


def prepare():
    os.chdir(ROOT)
    for var in list(os.environ):
        if var.startswith(("FAY_", "PG", "COMPOSE_", "S3_")) or var in ("DATABASE_URL", "MIGRATION_DATABASE_URL"):
            del os.environ[var]
    sp.run(["cargo", "build", "--locked"], check=True)


if __name__ == "__main__":
    prepare()
    run(False)
    run(True)
