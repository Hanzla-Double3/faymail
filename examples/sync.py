"""Print new mail and remember the position. Run it again to continue.

FAYMAIL_URL=https://mail.example.org FAYMAIL_KEY=fm_... python3 examples/sync.py
"""
import json
import os
from pathlib import Path
import urllib.request

URL, KEY = os.environ["FAYMAIL_URL"].rstrip("/"), os.environ["FAYMAIL_KEY"]
STATE = Path(os.environ.get("FAYMAIL_STATE", "faymail.cursor"))


def call(method, path, body=None):
    request = urllib.request.Request(
        f"{URL}/v1/{path}", method=method, data=json.dumps(body).encode() if body else None,
        headers={"Authorization": "Bearer " + KEY, "Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


cursor, more = STATE.read_text().strip() if STATE.exists() else "0", True
while more:
    page = call("POST", "mail/sync", {"last_email_id": cursor, "limit": 50})
    for summary in page["emails"]:
        mail = call("GET", "mail/" + summary["id"])
        print(f"{mail['received_at']}  {mail['from']}  {mail['subject']}")
    # Save the cursor only after handling the page. A crash repeats a page
    # instead of losing one.
    cursor, more = page["next_last_email_id"], page["has_more"]
    STATE.write_text(cursor)
