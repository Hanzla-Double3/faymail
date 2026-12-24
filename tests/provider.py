"""Fake Resend and SES SMTP endpoint. Runs in a container on an internal network."""
import base64
import json
import os
from pathlib import Path
import socketserver
import ssl
import time
import uuid

LAB = Path("/lab")


class Session(socketserver.BaseRequestHandler):
    def say(self, text):
        self.sock.sendall(text.encode() + b"\r\n")

    def handle(self):
        self.sock, host, login = self.request, None, None
        sender, rcpts = None, []
        stream = self.sock.makefile("rb")
        self.say("220 provider")
        while line := stream.readline():
            fault = (LAB / "fault").read_text()
            text = line.decode().strip()
            verb = text.split(" ")[0].upper()
            if verb == "EHLO":
                offer = "AUTH PLAIN" if host else "8BITMIME" if fault == "plaintext" else "STARTTLS"
                self.say("250-provider\r\n250 " + offer)
            elif verb == "STARTTLS":
                self.say("220 go")
                names = []
                tls = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
                tls.load_cert_chain(LAB / "server.pem", LAB / "server.key")
                tls.sni_callback = lambda sock, name, ctx: names.append(name)
                self.sock = tls.wrap_socket(self.sock, server_side=True)
                stream, host = self.sock.makefile("rb"), names[0]
            elif verb == "AUTH":
                assert host, "credentials sent without TLS"
                login = base64.b64decode(text.split(" ")[2]).decode().split("\0")[1:]
                if [host, *login] in json.loads((LAB / "accounts.json").read_text()):
                    self.say("235 ok")
                else:
                    login = None
                    self.say("535 5.7.8 bad credentials")
            elif verb == "MAIL":
                sender, rcpts = text, []
                self.say("250 ok" if login else "530 authentication required")
            elif verb == "RCPT":
                (LAB / "reached").touch()
                if fault == "hang-rcpt":
                    time.sleep(6)
                if fault == "reject-rcpt" and "bad@" in text:
                    self.say("550 5.1.1 no such user")
                else:
                    rcpts.append(text.split("<")[1].split(">")[0])
                    self.say("250 ok")
            elif verb == "DATA":
                self.say("354 go")
                parts = []
                while (part := stream.readline()) != b".\r\n":
                    if not part:
                        return
                    parts.append(part.removeprefix(b"."))
                body = b"".join(parts)
                started = time.time()
                if fault == "slow":
                    time.sleep(1)
                if fault in ("defer", "reject"):
                    self.say("451 4.3.0 busy" if fault == "defer" else "554 5.7.1 content refused")
                    continue
                out = LAB / "out" / f"{time.time_ns()}-{uuid.uuid4()}"
                out.with_suffix(".tmp").write_text(json.dumps(
                    {"host": host, "login": login, "from": sender, "to": rcpts, "raw": body.decode(),
                     "started": started, "ended": time.time()}))
                os.rename(out.with_suffix(".tmp"), out.with_suffix(".json"))
                if fault == "drop":
                    self.sock.close()
                    return
                if fault == "hang":
                    time.sleep(6)
                self.say("250 2.0.0 provider-id")
            elif verb == "QUIT":
                self.say("221 bye")
                return
            else:
                self.say("250 ok")


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = daemon_threads = True


Server(("0.0.0.0", 587), Session).serve_forever()
