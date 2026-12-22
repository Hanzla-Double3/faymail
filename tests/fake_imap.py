"""A small IMAP server holding synthetic mail, for import tests. It records
every command so tests can check that importing never changes the old mailbox."""
import re
import socket
import socketserver
import ssl
import threading
import time


def message(subject, mid=None, body="Hello", sender="old@source.test", size=0):
    head = f"From: {sender}\r\nTo: alice@source.test\r\nSubject: {subject}\r\nDate: Tue, 3 Feb 2026 10:00:00 +0000\r\n"
    if mid:
        head += f"Message-ID: <{mid}>\r\n"
    text = (head + "\r\n" + body + "\r\n").encode()
    if size > len(text):
        text += b"x" * (size - len(text) - 2) + b"\r\n"
    return text


class Mailbox:
    def __init__(self, validity=1):
        self.validity = validity
        self.next_uid = 1
        self.messages = []  # (uid, flags, internaldate, raw)

    def add(self, raw, flags=(), date="03-Feb-2026 10:00:00 +0000"):
        self.messages.append((self.next_uid, list(flags), date, raw))
        self.next_uid += 1
        return self.next_uid - 1


class Account:
    def __init__(self, user, password):
        self.user = user
        self.password = password
        self.folders = {}  # name -> (flags, Mailbox)
        self.refuse_fetch = set()  # (folder, uid) the server will not hand over
        self.busy = 0  # logins refused as too many connections
        self.imap_off = False
        self.commands = []

    def folder(self, name, flags=(), validity=1):
        box = Mailbox(validity)
        self.folders[name] = (list(flags), box)
        return box


def parse_set(text, highest):
    out = set()
    for part in text.split(","):
        if ":" in part:
            a, b = part.split(":")
            a = highest if a == "*" else int(a)
            b = highest if b == "*" else int(b)
            out.update(range(min(a, b), max(a, b) + 1))
        else:
            out.add(highest if part == "*" else int(part))
    return out


def quote(name):
    return '"' + name.replace("\\", "\\\\").replace('"', '\\"') + '"'


def args(text):
    """Splits IMAP arguments: quoted strings, parenthesised groups, atoms."""
    out, i = [], 0
    while i < len(text):
        c = text[i]
        if c == " ":
            i += 1
        elif c == '"':
            j, s = i + 1, ""
            while text[j] != '"':
                if text[j] == "\\":
                    j += 1
                s += text[j]
                j += 1
            out.append(s)
            i = j + 1
        elif c == "(":
            depth, j = 0, i
            while True:
                depth += text[j] == "("
                depth -= text[j] == ")"
                j += 1
                if depth == 0:
                    break
            out.append(text[i:j])
            i = j
        else:
            j = i
            while j < len(text) and text[j] != " ":
                if text[j] == "[":
                    j = text.index("]", j)
                j += 1
            out.append(text[i:j])
            i = j
    return out


class Handler(socketserver.StreamRequestHandler):
    def setup(self):
        server = self.server
        if server.tls_mode == "tls":
            self.request = server.context.wrap_socket(self.request, server_side=True)
        super().setup()

    def send(self, data):
        if isinstance(data, str):
            data = data.encode()
        self.wfile.write(data)
        self.wfile.flush()

    def handle(self):
        server = self.server
        account = None
        current = None
        self.send("* OK [CAPABILITY IMAP4rev1] fake ready\r\n")
        while True:
            line = self.rfile.readline()
            if not line:
                return
            text = line.decode(errors="replace").rstrip("\r\n")
            # A literal argument, as for a non-ASCII password.
            m = re.search(r"\{(\d+)\}$", text)
            while m:
                self.send("+ go ahead\r\n")
                data = self.rfile.read(int(m.group(1))).decode()
                rest = self.rfile.readline().decode().rstrip("\r\n")
                text = text[:m.start()] + '"' + data.replace("\\", "\\\\").replace('"', '\\"') + '"' + rest
                m = re.search(r"\{(\d+)\}$", text)
            tag, _, rest = text.partition(" ")
            cmd, _, params = rest.partition(" ")
            cmd = cmd.upper()
            if cmd == "UID":
                sub, _, params = params.partition(" ")
                cmd = "UID " + sub.upper()
            if account is not None:
                account.commands.append(cmd)
            server.log.append(cmd)
            if cmd == "CAPABILITY":
                caps = "IMAP4rev1"
                if server.tls_mode == "starttls" and not isinstance(self.connection, ssl.SSLSocket):
                    caps += " STARTTLS"
                if server.tls_mode == "plain":
                    caps += " LOGINDISABLED" if server.login_disabled else ""
                self.send(f"* CAPABILITY {caps}\r\n{tag} OK done\r\n")
            elif cmd == "STARTTLS":
                self.send(f"{tag} OK begin TLS\r\n")
                self.connection = server.context.wrap_socket(self.request, server_side=True)
                self.request = self.connection
                self.rfile = self.connection.makefile("rb")
                self.wfile = self.connection.makefile("wb")
            elif cmd == "LOGIN":
                user, password = args(params)[:2]
                found = server.accounts.get(user)
                if found and found.busy > 0:
                    found.busy -= 1
                    self.send(f"{tag} NO [UNAVAILABLE] Too many simultaneous connections. (Failure)\r\n")
                elif found and found.imap_off:
                    self.send(f"{tag} NO [ALERT] Your account is not enabled for IMAP use. Please visit your settings page and enable your account for IMAP access.\r\n")
                elif found and found.password == password:
                    account = found
                    account.commands.append("LOGIN")
                    self.send(f"{tag} OK [CAPABILITY IMAP4rev1] {user} authenticated\r\n")
                else:
                    self.send(f"{tag} NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)\r\n")
            elif cmd == "LIST":
                for name, (flags, _) in account.folders.items():
                    self.send(f"* LIST ({' '.join(flags)}) \"/\" {quote(name)}\r\n")
                self.send(f"{tag} OK done\r\n")
            elif cmd in ("EXAMINE", "SELECT"):
                name = args(params)[0]
                if name not in account.folders:
                    self.send(f"{tag} NO no such folder\r\n")
                    continue
                current = account.folders[name][1]
                current_name = name
                self.send(f"* {len(current.messages)} EXISTS\r\n* OK [UIDVALIDITY {current.validity}] ok\r\n"
                          f"* OK [UIDNEXT {current.next_uid}] ok\r\n{tag} OK [READ-ONLY] done\r\n")
            elif cmd == "FETCH":
                seqs, items = params.split(" ", 1)
                for n, (uid, flags, date, raw) in enumerate(current.messages, 1):
                    if n in parse_set(seqs, len(current.messages)):
                        self.send(f"* {n} FETCH (RFC822.SIZE {len(raw)})\r\n")
                self.send(f"{tag} OK done\r\n")
            elif cmd == "UID SEARCH":
                rng = params.split(" ", 1)[1]
                highest = current.messages[-1][0] if current.messages else 0
                wanted = parse_set(rng, highest)
                found = [str(u) for (u, *_r) in current.messages if u in wanted]
                self.send(f"* SEARCH {' '.join(found)}\r\n{tag} OK done\r\n")
            elif cmd == "UID FETCH":
                uids, items = params.split(" ", 1)
                highest = current.messages[-1][0] if current.messages else 0
                wanted = parse_set(uids, highest)
                refused = False
                for n, (uid, flags, date, raw) in enumerate(current.messages, 1):
                    if uid not in wanted:
                        continue
                    whole = "BODY.PEEK[]" in items
                    if whole and server.delay:
                        time.sleep(server.delay)
                    if whole and (current_name, uid) in account.refuse_fetch:
                        refused = True
                        continue
                    parts = [f"UID {uid}"]
                    if "FLAGS" in items:
                        parts.append(f"FLAGS ({' '.join(flags)})")
                    if "INTERNALDATE" in items:
                        parts.append(f'INTERNALDATE "{date}"')
                    if "RFC822.SIZE" in items:
                        parts.append(f"RFC822.SIZE {len(raw)}")
                    out = (f"* {n} FETCH (" + " ".join(parts)).encode()
                    if "HEADER.FIELDS" in items:
                        head = raw.split(b"\r\n\r\n", 1)[0].split(b"\r\n")
                        keep = b"".join(h + b"\r\n" for h in head
                                        if h.lower().startswith((b"message-id:", b"subject:"))) + b"\r\n"
                        out += b" BODY[HEADER.FIELDS (MESSAGE-ID SUBJECT)] {%d}\r\n" % len(keep) + keep
                    elif "BODY.PEEK[HEADER]" in items:
                        head = raw.split(b"\r\n\r\n", 1)[0] + b"\r\n\r\n"
                        out += b" BODY[HEADER] {%d}\r\n" % len(head) + head
                    elif whole:
                        out += b" BODY[] {%d}\r\n" % len(raw) + raw
                    self.send(out + b")\r\n")
                if refused:
                    self.send(f"{tag} NO Some messages could not be FETCHed (Failure)\r\n")
                else:
                    self.send(f"{tag} OK done\r\n")
            elif cmd == "NOOP":
                self.send(f"{tag} OK done\r\n")
            elif cmd == "LOGOUT":
                self.send(f"* BYE bye\r\n{tag} OK done\r\n")
                return
            else:
                self.send(f"{tag} BAD unknown command\r\n")


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def start(port, tls_mode="tls", cert="cert.pem", key="key.pem", login_disabled=False):
    server = Server(("127.0.0.1", port), Handler)
    server.tls_mode = tls_mode
    server.login_disabled = login_disabled
    server.accounts = {}
    server.log = []
    server.delay = 0
    server.context = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
    server.context.load_cert_chain(cert, key)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server
