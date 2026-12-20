"""Receive signed FayMail events. Put an HTTPS proxy in front of it.

FAYMAIL_WEBHOOK_SECRET=fmwh_... python3 examples/webhook.py
"""
import hashlib
import hmac
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import time

SECRET = os.environ["FAYMAIL_WEBHOOK_SECRET"].encode()
seen = set()  # Use a database table with a unique key in a real receiver.


def valid(headers, body):
    timestamp = headers.get("FayMail-Timestamp", "")
    if not timestamp.isdecimal() or abs(time.time() - int(timestamp)) > 300:
        return False
    digest = hmac.new(SECRET, timestamp.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest("v1=" + digest, headers.get("FayMail-Signature", ""))


class Receiver(BaseHTTPRequestHandler):
    def do_POST(self):
        size = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(size) if size <= 65536 else b""
        ok = valid(self.headers, body)
        if ok:
            event = json.loads(body)
            # The same event can arrive more than once.
            if event["event_id"] not in seen:
                seen.add(event["event_id"])
                # send.status only arrives with "send_events": true in the mailbox's settings.
                what = f"New mail {event['email_id']}" if event["type"] == "mail.received" else f"Update on send {event['send_id']}"
                print(f"{what} in mailbox {event['mailbox_id']}", flush=True)
        self.send_response(204 if ok else 401)
        self.end_headers()

    def log_message(self, *_):
        pass


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", int(os.environ.get("PORT", "9000"))), Receiver).serve_forever()
