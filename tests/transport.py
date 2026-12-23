"""Run with python3 tests/transport.py. No third-party Python packages."""
import os
from pathlib import Path
import shutil
import smtplib
import signal
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/debug/faymail"
ALICE, BOB = "alice@one.test", "bob@two.test"
EXTERNAL = "user@outside.test"


class Client(smtplib.SMTP):
    def _get_socket(self, host, port, timeout):
        sock = socket.socket(socket.AF_UNIX)
        sock.settimeout(5)
        sock.connect(f".local/sockets/{host}.sock")
        return sock


def wait_for(check, seconds=20):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(.3)
    raise TimeoutError(check)


# A stopped run cleans up its containers and volumes too.
signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))


# The Maddy image declares a volume at /data. Without -v, "down" leaves it behind.
def lab(*args):
    subprocess.run(["./lab", *args], check=True, timeout=60)


def ready():
    try:
        with Client("inbound", local_hostname="test.local") as client:
            return client.noop()[0] == 250
    except (OSError, smtplib.SMTPException):
        return False


def send(port, sender, recipients, subject, expected=250):
    with Client(port, local_hostname="test.local") as client:
        client.ehlo()
        result = client.mail(sender)
        if result[0] == 250:
            for addr, code in recipients:
                result = client.rcpt(addr)
                assert result[0] == code, (addr, result)
            if any(code == 250 for _, code in recipients):
                result = client.data(
                    f"From: {sender}\r\nTo: hidden@invalid.test\r\n"
                    f"Subject: {subject}\r\n\r\n.line one\r\n..line two\r\n"
                )
        assert result[0] == expected, (subject, result, expected)
        return result


def attempts(sink, address):
    path = Path(".local/capture") / sink / address / "attempts"
    return path.read_text().splitlines() if path.exists() else []


def checks():
    lab("up", "-d")
    wait_for(ready)
    send("inbound", EXTERNAL, [("missing@one.test", 550)], "unknown", 550)
    send("inbound", ALICE, [(EXTERNAL, 550)], "open relay", 550)
    send("submit", "unknown@one.test", [(EXTERNAL, 550)], "bad sender", 550)
    print("PASS unknown addresses, public relaying and unauthorized submission rejected")
    # No Rust service yet. The queue must survive a full container replacement.
    send("inbound", EXTERNAL, [(ALICE, 250), ("bad@two.test", 550)], "queued")
    lab("down", "-v")
    with subprocess.Popen([BIN, "serve"]) as server:
        try:
            wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
            lab("up", "-d")
            wait_for(ready)
            wait_for(lambda: attempts("inbox", ALICE))
            inbox = Path(".local/capture/inbox")
            raw = next((inbox / ALICE).glob("*.eml")).read_bytes()
            assert b"Subject: queued" in raw and raw.endswith(b".line one\r\n..line two\r\n")
            assert not (inbox / "bad@two.test").exists()
            print("PASS queue recovery after container replacement, mixed RCPT and dot transparency")

            # A burst beyond the session limit waits. It is not turned away.
            clients = [socket.socket(socket.AF_UNIX) for _ in range(12)]
            for client in clients:
                client.settimeout(5)
                client.connect(".local/sockets/inbox.sock")
            for client in clients:
                assert client.recv(100).startswith(b"220 ")
                client.close()
            print("PASS deliveries beyond the session limit wait for a free slot")

            marker = Path(f".local/inbox-{BOB}.defer")
            marker.touch()
            send("inbound", EXTERNAL, [(ALICE, 250), (BOB, 250)], "partial")
            wait_for(lambda: len(attempts("inbox", BOB)) >= 1)
            marker.unlink()
            wait_for(lambda: len(attempts("inbox", BOB)) >= 2)
            assert len(attempts("inbox", ALICE)) == 2, attempts("inbox", ALICE)
            assert len(set(attempts("inbox", BOB))) == 1, attempts("inbox", BOB)
            print("PASS only deferred LMTP recipient retried, identical raw digest")

            for sender, sink in [(ALICE, "resend"), (BOB, "ses")]:
                result = send("submit", sender, [(EXTERNAL, 250)], sink)
                assert len(attempts(sink, EXTERNAL)) == 1
                print("PASS", sink, result)
            for fault, code in [("defer", 451), ("reject", 550)]:
                flag = Path(f".local/ses-{EXTERNAL}.{fault}")
                flag.touch()
                result = send("submit", BOB, [(EXTERNAL, 250)], fault, code)
                flag.unlink()
                print("PASS", fault, result)
            # Maddy periodically reloads the file table without a restart.
            new = "new@two.test"
            send("inbound", EXTERNAL, [(new, 550)], "pending", 550)
            config = Path("config/tenants.toml")
            config.write_text(config.read_text().replace(f'"{BOB}"', f'"{BOB}", "{new}"'))
            subprocess.run([BIN, "routes"], check=True)

            def active():
                with Client("inbound", local_hostname="test.local") as client:
                    client.ehlo()
                    client.mail(EXTERNAL)
                    return client.rcpt(new)[0] == 250

            wait_for(active, seconds=35)
            send("inbound", EXTERNAL, [(new, 250)], "new mailbox")
            wait_for(lambda: attempts("inbox", new))
            print("PASS live recipient table reload")
        finally:
            server.terminate()


def run():
    os.chdir(ROOT)
    subprocess.run(["cargo", "build", "--locked"], check=True)
    with tempfile.TemporaryDirectory(prefix="faylab-") as tmp:
        shutil.copytree("config", Path(tmp) / "config")
        for file in ["lab", "compose.yaml"]:
            shutil.copy(file, tmp)
        os.chdir(tmp)
        os.environ["COMPOSE_PROJECT_NAME"] = f"faylab{os.getpid()}"
        subprocess.run([BIN, "routes"], check=True)
        try:
            checks()
        except Exception:
            lab("logs")
            raise
        finally:
            lab("down", "-v")
            os.chdir(ROOT)


if __name__ == "__main__":
    run()
