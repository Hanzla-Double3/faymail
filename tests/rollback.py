"""Upgrade from the previous release to this version, go back, and upgrade again.

The previous release is the newest v* tag before this commit. FAY_PREVIOUS names
another tag or commit. Needs the repository's tags.
"""
import io
import json
import os
from pathlib import Path
import shutil
import smtplib
import subprocess as sp
import tarfile
import tempfile

import deploy as suite
from deploy import ALICE, HOST, ROOT, Site, container, deploy, local_dns, owner_sql
from transport import wait_for


def git(*args):
    return sp.check_output(["git", *args], cwd=ROOT)


def previous_release():
    if named := os.environ.get("FAY_PREVIOUS"):
        return named
    here = git("tag", "--points-at", "HEAD").decode().split()
    tags = git("tag", "--merged", "HEAD", "--list", "v*", "--sort=-v:refname").decode().split()
    return next((tag for tag in tags if tag not in here), None)


def switch(files):
    """Replace the program files, as git checkout does, and keep the installation's data."""
    for item in Path(".").iterdir():
        if item.name in (".env", ".local", "backups"):
            continue
        shutil.rmtree(item) if item.is_dir() else item.unlink()
    shutil.copytree(files, ".", dirs_exist_ok=True)


def exercise(old, new):
    site = Site()
    del os.environ["FAY_IMAGE"]
    subjects = []

    def use(version):
        files, image = version
        switch(files)
        # Named in .env, as the deployment guide describes.
        kept = [line for line in Path(".env").read_text().splitlines() if not line.startswith("FAY_IMAGE=")]
        Path(".env").write_text("\n".join([*kept, "FAY_IMAGE=" + image, ""]))
        site.up()

    def delivered(subject):
        try:
            site.send(subject)
            return True
        except smtplib.SMTPDataError as e:
            if e.smtp_code != 450:  # A sender check had no DNS answer. Senders try again.
                raise
            return False

    def receive(subject):
        wait_for(lambda: delivered(subject), 60)
        subjects.append(subject)
        wait_for(lambda: [m["subject"] for m in site.sync(reader)] == subjects, 60)

    def send(name):
        body = {"to": ["buyer@outside.test"], "subject": name, "text": "hi"}
        sent[name] = site.call(sender, "POST", "send", body, 202, **{"Idempotency-Key": name.replace(" ", "-")})["id"]
        assert {s["id"] for s in site.call(sender, "GET", "send")["sends"]} == set(sent.values())

    sent = {}
    try:
        switch(old[0])
        deploy("init", HOST)
        local_dns()
        use(old)
        admin = json.loads(deploy("tenant-create", "One", "5000000").splitlines()[-1])["token"]
        site.call(admin, "POST", "admin/domains", {"domain": "one.test"})
        owner_sql("UPDATE domains SET verified_at=now()")
        box = site.call(admin, "POST", "admin/mailboxes", {"address": ALICE})["mailbox_id"]
        reader, sender = (site.call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": scope})["token"]
                          for scope in ("mail:read", "mail:send"))
        site.call(admin, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})

        def accepted():
            with site.smtp() as client:
                client.mail("")
                return client.rcpt(ALICE)[0] == 250
        wait_for(accepted, 120)
        receive("previous release")
        send("previous release")
        # Compose may print its progress above the answer.
        number = lambda query: int(owner_sql(query).splitlines()[-1])
        jobs = lambda: number("SELECT count(*) FROM forward_jobs")
        for step, version in [("upgraded", new), ("rolled back", old), ("upgraded again", new)]:
            use(version)
            wait_for(accepted, 120)
            if step == "upgraded":
                site.call(admin, "POST", "admin/mailboxes", {"address": "archive@one.test"})
                site.call(admin, "POST", f"admin/mailboxes/{box}/forwarding/targets", {"address": "archive@one.test"})
            before = jobs()
            receive(step)
            # The earlier release does not know forwarding: it queues nothing, and mail stays.
            assert jobs() == before + (step != "rolled back"), (step, before, jobs())
            send(step)
            if step == "rolled back":
                # Nor may it send a forward that was still waiting: it would go out empty.
                owner_sql(f"UPDATE sends SET forward_target=gen_random_uuid(),next_attempt_at=now(),attempts=0 WHERE send_id='{sent[step]}'")
                owner_sql(f"UPDATE sends SET next_attempt_at=now(),attempts=0 WHERE send_id='{sent['upgraded']}'")
                tries = lambda name: number(f"SELECT attempts FROM sends WHERE send_id='{sent[name]}'")
                wait_for(lambda: tries("upgraded") > 0, 60)
                assert tries("rolled back") == 0, "the earlier release tried a forward"
                owner_sql(f"UPDATE sends SET forward_target=NULL WHERE send_id='{sent[step]}'")
            assert "Verified" in deploy("verify")
            running = sp.check_output(["docker", "inspect", "-f", "{{.Config.Image}}", container("api")], text=True).strip()
            assert running == version[1], running
            assert site.call(admin, "GET", "admin")["mailboxes"][0]["address"] == ALICE
            print("PASS", step, "with mail, keys and queued sends intact")
    except BaseException:
        print(sp.run(["./deploy", "compose", "logs", "--tail", "25"], capture_output=True, text=True).stdout[-9000:])
        raise
    finally:
        # Up to 0.1.34 Maddy had an unnamed volume. Compose keeps it when it replaces
        # the container, and then "down -v" leaves it.
        maddy = sp.run(["./deploy", "compose", "ps", "-aq", "maddy"], capture_output=True, text=True).stdout.split()
        volumes = sp.run(["docker", "inspect", "-f", '{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}} {{end}}{{end}}', *maddy],
                         capture_output=True, text=True).stdout.split() if maddy else []
        sp.run(["./deploy", "compose", "down", "-v", "--remove-orphans"], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        if volumes:
            sp.run(["docker", "volume", "rm", "-f", *volumes], stdout=sp.DEVNULL, stderr=sp.DEVNULL)


if __name__ == "__main__":
    previous = previous_release()
    if not previous:
        print("SKIPPED: there is no earlier release to go back to")
        raise SystemExit
    for var in list(os.environ):
        if var.startswith(("FAY_", "PG", "COMPOSE_", "S3_")) or var in ("DATABASE_URL", "MIGRATION_DATABASE_URL"):
            del os.environ[var]
    print("-- between", previous, "and this version")
    with tempfile.TemporaryDirectory(prefix="fay-rollback-") as tmp:
        files = {name: Path(tmp, name) for name in ("old", "new", "site")}
        for path in files.values():
            path.mkdir()
        with tarfile.open(fileobj=io.BytesIO(git("archive", previous))) as tar:
            tar.extractall(files["old"], filter="data")
        os.chdir(files["new"])
        suite.checkout()
        images = {name: f"faymail:rollback-{name}-{os.getpid()}" for name in ("old", "new")}
        try:
            for name, image in images.items():
                sp.run(["docker", "build", "-q", "-t", image, "."], cwd=files[name], check=True, stdout=sp.DEVNULL)
            os.chdir(files["site"])
            exercise((files["old"], images["old"]), (files["new"], images["new"]))
        finally:
            os.chdir(ROOT)
            sp.run(["docker", "rmi", "-f", *images.values()], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
