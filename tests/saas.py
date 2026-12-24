"""Hosted mode: product page, sign-up, email sign-in, plans, trials and the
platform console. System mail is queued and read back from the database."""
import collections
import html.parser
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess as sp
import time
import urllib.error
import urllib.request

from foundation import BIN, call, cli, prepare, run
from transport import wait_for

PUBLIC = "https://mail.example.test"
# A directory to keep screenshots of the public pages in. Read before prepare() clears FAY_ settings.
SHOTS = os.environ.get("FAY_SHOTS")


def request(method, path, body=None, headers=None, status=200):
    req = urllib.request.Request(
        f"http://127.0.0.1:{os.environ['FAY_API_PORT']}{path}", method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json", **(headers or {})})
    try:
        res = urllib.request.urlopen(req, timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    raw = res.read()
    assert res.status == status, (path, res.status, status, raw)
    return res, raw


def api(method, path, body=None, status=200, headers=None):
    res, raw = request(method, "/v1/" + path, body, headers, status)
    return (json.loads(raw) if raw.startswith(b"{") else raw), res


def sign_in_page():
    """Which links the first sign-in page offers, rendered in a real browser."""
    from playwright.sync_api import sync_playwright
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
        try:
            page = browser.new_page()
            page.goto(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/app#/signin")
            page.get_by_role("button", name="Sign in", exact=True).wait_for(timeout=8000)
            return {name for name in ("Sign up", "Sign in with an API key")
                    if page.get_by_text(name, exact=True).count()}
        finally:
            browser.close()


def sql(statement):
    return sp.check_output([
        "docker", "exec", f"fayfoundation{os.getpid()}-db-1", "psql",
        "-U", "fay_owner", "-d", "faymail", "-v", "ON_ERROR_STOP=1", "-Atc", statement
    ], text=True).strip()


def last_mail(to):
    text = sql(f"SELECT content->>'text' FROM sends WHERE recipients=ARRAY['{to}'] ORDER BY created_at DESC LIMIT 1")
    count = int(sql(f"SELECT count(*) FROM sends WHERE recipients=ARRAY['{to}']"))
    return text, count


def send(token, text, status):
    request("POST", "/v1/send", {"to": ["a@b.test"], "subject": "Hi", "text": text},
            {"Authorization": "Bearer " + token, "Idempotency-Key": re.sub("[^a-z]", "-", text.lower())}, status)


def link(to, kind):
    text, _ = last_mail(to)
    found = re.search(PUBLIC + r"/app#/" + kind + r"/(fl_[0-9a-f]{64})", text)
    assert found, text
    return found.group(1)


def start(**env):
    proc = sp.Popen([BIN, "api"], env={**os.environ, **env})
    wait_for(lambda: proc.poll() is None and up())
    return proc


def up():
    try:
        request("GET", "/healthz")
        return True
    except (urllib.error.URLError, ConnectionError):
        return False


def cookie_of(res):
    value = res.headers["Set-Cookie"]
    assert "HttpOnly" in value and "Path=/v1" in value, value
    return value.split(";")[0]


def signed_in(email, password):
    keys, res = api("POST", "signin", {"email": email, "password": password})
    return keys["keys"], "; ".join(c.split(";")[0] for c in res.headers.get_all("Set-Cookie"))


def team(ops, tenant):
    """Admins add people; each person manages their own password and recovery address."""
    call(ops, "POST", "admin/people", {"email": "not an address"}, 400)
    call(ops, "POST", "admin/people", {"email": "a@user.test", "mailbox_id": tenant}, 400)
    added = call(ops, "POST", "admin/people", {"email": "Helper@User.test"})
    assert added["password_link"] == {"emailed_to": "helper@user.test"} and added["created"], added
    call(ops, "POST", "admin/people", {"email": "helper@user.test"}, 409)
    api("POST", "password", {"token": link("helper@user.test", "password"), "password": "trusty blue kettle"})
    keys, cookies = signed_in("helper@user.test", "trusty blue kettle")
    assert [k["scope"] for k in keys] == ["admin"] and keys[0]["tenant_id"] == tenant
    helper = {"Cookie": cookies, "X-FayMail-Key": keys[0]["key_id"]}
    members = call(ops, "GET", "admin")["members"]
    me = next(m for m in members if m["email"] == "helper@user.test")
    assert me["admin"] and me["mailbox_id"] is None and me["recovery_email"] is None
    assert api("DELETE", f"admin/people/{me['identity_id']}", headers=helper, status=409)[0]["error"] == "cannot_remove_self"
    # A link the admin asks for goes to the person; it is never handed to the admin.
    sent = call(ops, "POST", f"admin/people/{me['identity_id']}/link")
    assert sent == {"emailed_to": "helper@user.test"}, sent
    call(ops, "POST", "admin/people/" + "0" * 8 + "-0000-4000-8000-" + "0" * 12 + "/link", status=404)

    box = sql("SELECT mailbox_id FROM mailboxes WHERE address='hello@one.test'")
    call(ops, "POST", "admin/people", {"mailbox_id": box, "recovery_email": "hello@one.test"}, 400)
    user = call(ops, "POST", "admin/people", {"mailbox_id": box, "recovery_email": "Home@User.test"})
    assert user["password_link"] == {"emailed_to": "home@user.test"}, user
    api("POST", "password", {"token": link("home@user.test", "password"), "password": "mailbox person secret"})
    keys, cookies = signed_in("hello@one.test", "mailbox person secret")
    assert sorted(k["scope"] for k in keys) == ["mail:read", "mail:send"], keys
    assert all(k["mailbox_id"] == box for k in keys)
    mine = {"Cookie": cookies, "X-FayMail-Key": keys[0]["key_id"]}
    # Reset links for a mailbox go to its recovery address.
    api("POST", "password/forgot", {"email": "hello@one.test"}, 202)
    assert "choose a new" in last_mail("home@user.test")[0]

    account = api("GET", "account", headers=mine)[0]
    assert account == {"email": "hello@one.test", "recovery_email": "home@user.test",
                       "password_set_at": account["password_set_at"],
                       "two_factor": {"enabled": False, "backup_codes_left": 0, "available": True}} and account["password_set_at"], account
    api("GET", "account", headers={"Cookie": cookie_of(api("POST", "session", headers={"Authorization": "Bearer " + ops})[1]),
                                   "X-FayMail-Key": call(ops, "GET", "me")["key_id"]}, status=404)
    api("PUT", "account/recovery", {"password": "a wrong guess here", "recovery_email": "new.home@user.test"}, 403, mine)
    api("PUT", "account/recovery", {"password": "mailbox person secret", "recovery_email": "hello@one.test"}, 400, mine)
    _, told = last_mail("home@user.test")
    changed = api("PUT", "account/recovery", {"password": "mailbox person secret", "recovery_email": "New.Home@user.test"}, 200, mine)[0]
    assert changed == {"recovery_email": "new.home@user.test"}
    text, count = last_mail("home@user.test")
    assert count == told + 1 and "was changed to new.home@user.test" in text, text
    api("PUT", "account/password", {"current": "a wrong guess here", "password": "another long secret"}, 403, mine)
    api("PUT", "account/password", {"current": "mailbox person secret", "password": "short"}, 400, mine)
    renewed, res = api("PUT", "account/password", {"current": "mailbox person secret", "password": "another long secret"}, 200, mine)
    assert len(renewed["keys"]) == 2 and len(res.headers.get_all("Set-Cookie")) == 2
    api("GET", "account", headers=mine, status=401)
    signed_in("hello@one.test", "another long secret")
    assert "people" in call(ops, "GET", "admin") and "person.added" in [a["action"] for a in call(ops, "GET", "admin")["audit"]]

    call(ops, "DELETE", f"admin/people/{me['identity_id']}")
    api("POST", "signin", {"email": "helper@user.test", "password": "trusty blue kettle"}, 403)
    api("GET", "admin", headers=helper, status=401)
    print("PASS admins add and remove people, mailbox users get links at their recovery address, and people change their own settings")


def code(to):
    found = re.search(r"Enter (\d{6}) to", last_mail(to)[0])
    assert found, last_mail(to)
    return found.group(1)


def two_step(ops):
    """Two-step sign-in for a mailbox user: codes by email, backup codes, and resets."""
    password, home = "another long secret", "new.home@user.test"
    keys, cookies = signed_in("hello@one.test", password)
    mine = {"Cookie": cookies, "X-FayMail-Key": keys[0]["key_id"]}
    api("POST", "account/two-factor/start", {"password": "a wrong guess here"}, 403, mine)
    step = api("POST", "account/two-factor/start", {"password": password}, 200, mine)[0]
    assert step["sent_to"] == "n•••@user.test" and step["reason"] is None and step["challenge"].startswith("fc_"), step
    assert "turn on two-step sign-in" in last_mail(home)[0]
    api("POST", "account/two-factor", {"challenge": step["challenge"], "code": "000000" if code(home) != "000000" else "111111"}, 403, mine)
    api("POST", "account/backup-codes", {"password": password}, 409, mine)
    backup = api("POST", "account/two-factor", {"challenge": step["challenge"], "code": code(home)}, 200, mine)[0]["backup_codes"]
    assert len(backup) == 10 and all(re.fullmatch(r"[2-9a-z]{5}-[2-9a-z]{5}", c) for c in backup), backup
    assert api("GET", "account", headers=mine)[0]["two_factor"] == {"enabled": True, "backup_codes_left": 10, "available": True}
    # The confirmation code works once.
    api("POST", "account/two-factor", {"challenge": step["challenge"], "code": code(home)}, 410, mine)

    first, res = api("POST", "signin", {"email": "hello@one.test", "password": password})
    assert "keys" not in first and not res.headers.get_all("Set-Cookie") and first["two_factor"]["sent_to"] == "n•••@user.test", first
    assert "finish signing in" in last_mail(home)[0]
    api("POST", "signin/code", {"challenge": "fc_" + "0" * 64, "code": "123456"}, 410)
    api("POST", "signin/code", {"challenge": "nonsense", "code": "123456"}, 400)
    done, res = api("POST", "signin/code", {"challenge": first["two_factor"]["challenge"], "code": " " + code(home)[:3] + " " + code(home)[3:]})
    assert sorted(k["scope"] for k in done["keys"]) == ["mail:read", "mail:send"] and len(res.headers.get_all("Set-Cookie")) == 2
    assert "backup_codes_left" not in done
    # A backup code, typed loosely, works once.
    step = api("POST", "signin", {"email": "hello@one.test", "password": password})[0]["two_factor"]
    used = api("POST", "signin/code", {"challenge": step["challenge"], "code": backup[0].upper().replace("-", " ")})[0]
    assert used["backup_codes_left"] == 9, used
    step = api("POST", "signin", {"email": "hello@one.test", "password": password})[0]["two_factor"]
    assert api("POST", "signin/code", {"challenge": step["challenge"], "code": backup[0]}, 403)[0]["error"] == "wrong_code"
    # Five wrong codes end the challenge.
    step = api("POST", "signin", {"email": "hello@one.test", "password": password})[0]["two_factor"]
    for _ in range(4):
        api("POST", "signin/code", {"challenge": step["challenge"], "code": "12345x"}, 403)
    right = code(home)
    api("POST", "signin/code", {"challenge": step["challenge"], "code": "000000" if right != "000000" else "111111"}, 403)
    api("POST", "signin/code", {"challenge": step["challenge"], "code": right}, 410)
    # Past five codes an hour no more are sent, but backup codes still finish.
    sent = last_mail(home)[1]
    step = api("POST", "signin", {"email": "hello@one.test", "password": password})[0]["two_factor"]
    assert step["sent_to"] is None and step["reason"] == "too_many_codes" and last_mail(home)[1] == sent, step
    assert api("POST", "signin/code", {"challenge": step["challenge"], "code": backup[1]})[0]["backup_codes_left"] == 8
    print("PASS two-step sign-in: emailed codes, backup codes once each, five tries, and five codes an hour")

    # A reset link sets the password but does not sign in past the second step.
    sql("DELETE FROM sign_in_codes")
    api("POST", "password/forgot", {"email": "hello@one.test"}, 202)
    reset, res = api("POST", "password", {"token": link(home, "password"), "password": "yet another secret"})
    assert reset == {"email": "hello@one.test", "keys": [], "two_factor": True} and not res.headers.get_all("Set-Cookie"), reset
    password = "yet another secret"
    challenge = api("POST", "signin", {"email": "hello@one.test", "password": password})[0]["two_factor"]["challenge"]
    done, res = api("POST", "signin/code", {"challenge": challenge, "code": code(home)})
    mine = {"Cookie": "; ".join(c.split(";")[0] for c in res.headers.get_all("Set-Cookie")), "X-FayMail-Key": done["keys"][0]["key_id"]}
    renewed = api("POST", "account/backup-codes", {"password": password}, 200, mine)[0]["backup_codes"]
    assert len(set(renewed) - set(backup)) == 10 and api("GET", "account", headers=mine)[0]["two_factor"]["backup_codes_left"] == 10
    sql("DELETE FROM sign_in_codes")
    step = api("POST", "signin", {"email": "hello@one.test", "password": password})[0]["two_factor"]
    api("POST", "signin/code", {"challenge": step["challenge"], "code": backup[2]}, 403)

    # Admins reset people who sign in only here; the operator resets anyone.
    members = call(ops, "GET", "admin")["members"]
    user = next(m for m in members if m["email"] == "hello@one.test")
    owner = next(m for m in members if m["email"] == "owner@user.test")
    assert user["two_factor"] and not owner["two_factor"]
    told = last_mail(home)[1]
    assert call(ops, "DELETE", f"admin/people/{owner['identity_id']}/two-factor", status=409)["error"] == "signs_in_elsewhere"
    call(ops, "DELETE", "admin/people/" + "0" * 8 + "-0000-4000-8000-" + "0" * 12 + "/two-factor", status=404)
    call(ops, "DELETE", f"admin/people/{user['identity_id']}/two-factor")
    text, count = last_mail(home)
    assert count == told + 1 and "turned off by an admin" in text, text
    assert "person.two_factor_reset" in [a["action"] for a in call(ops, "GET", "admin")["audit"]]
    assert "keys" in api("POST", "signin", {"email": "hello@one.test", "password": password})[0]

    sql("DELETE FROM sign_in_codes")
    keys, cookies = signed_in("hello@one.test", password)
    mine = {"Cookie": cookies, "X-FayMail-Key": keys[0]["key_id"]}
    step = api("POST", "account/two-factor/start", {"password": password}, 200, mine)[0]
    api("POST", "account/two-factor", {"challenge": step["challenge"], "code": code(home)}, 200, mine)
    ops_keys, ops_cookies = signed_in("owner@user.test", "a brand new passphrase")
    console = {"Cookie": ops_cookies, "X-FayMail-Key": next(k for k in ops_keys if k["scope"] == "platform")["key_id"]}
    people = api("GET", "platform/identities", headers=console)[0]["data"]
    assert next(p for p in people if p["email"] == "hello@one.test")["two_factor"]
    api("DELETE", "platform/identities/" + "0" * 8 + "-0000-4000-8000-" + "0" * 12 + "/two-factor", headers=console, status=404)
    api("DELETE", f"platform/identities/{user['identity_id']}/two-factor", headers=console)
    assert "turned off by the server operator" in last_mail(home)[0]
    assert not api("GET", "account", headers=mine)[0]["two_factor"]["enabled"]

    sql("DELETE FROM sign_in_codes")
    step = api("POST", "account/two-factor/start", {"password": password}, 200, mine)[0]
    api("POST", "account/two-factor", {"challenge": step["challenge"], "code": code(home)}, 200, mine)
    api("DELETE", "account/two-factor", {"password": "a wrong guess here"}, 403, mine)
    assert api("DELETE", "account/two-factor", {"password": password}, 200, mine)[0] == {"enabled": False}
    assert "turned off from Your account" in last_mail(home)[0]
    assert "keys" in api("POST", "signin", {"email": "hello@one.test", "password": password})[0]
    print("PASS reset links stop at the second step, backup codes renew, and admins, the operator and the person turn it off")


def invite(*args, env=None):
    return sp.run([BIN, "invite", *args], env={**os.environ, **(env or {})}, capture_output=True, text=True)


def passwords(ops, system):
    """Email and password sign-in for an operator who also runs a tenant."""
    tenant = sql("SELECT tenant_id FROM tenants WHERE name='Operator'")
    mailing = {"FAY_PUBLIC_URL": PUBLIC, "FAY_SYSTEM_SEND_KEY": system}
    assert invite("not-an-address", "--operator").returncode
    assert "Name --operator" in invite("owner@user.test").stderr
    assert "no tenant" in invite("owner@user.test", "--tenant", "0" * 8 + "-0000-4000-8000-" + "0" * 12).stderr
    printed = invite("someone@user.test", "--tenant", tenant, "--print")
    assert printed.returncode == 0 and "/app#/password/fl_" in printed.stdout and last_mail("someone@user.test")[1] == 0
    made = invite("Owner@User.test", "--operator", "--tenant", tenant, env=mailing)
    assert made.returncode == 0 and "Emailed a set-password link to owner@user.test" in made.stdout, made
    proc = start(**mailing)
    try:
        token = link("owner@user.test", "password")
        api("POST", "signin", {"email": "owner@user.test", "password": "anything at all"}, 401)
        assert api("POST", "password/link", {"token": token})[0] == {"email": "owner@user.test"}
        api("POST", "password/link", {"token": "fl_" + "0" * 64}, 410)
        api("POST", "password/link", {"token": "nonsense"}, 400)
        for weak, reason in (("short", "password_too_short"), ("q1w2e3r4t5y6", "password_too_common"),
                             ("owner-likes-long-walks", "password_has_email"), ("x" * 129, "password_invalid")):
            assert api("POST", "password", {"token": token, "password": weak}, 400)[0]["error"] == reason
        chosen, res = api("POST", "password", {"token": token, "password": "correct horse battery staple"})
        assert sorted(k["scope"] for k in chosen["keys"]) == ["admin", "platform"], chosen
        assert len(res.headers.get_all("Set-Cookie")) == 2
        assert sql("SELECT last_sign_in_at IS NOT NULL FROM identities WHERE email='owner@user.test'") == "t"
        api("POST", "password", {"token": token, "password": "another fine password"}, 410)
        print("PASS invitations, set-password links and password rules")

        api("POST", "signin", {"email": "owner@user.test", "password": "correct horse battery stapler"}, 401)
        api("POST", "signin", {"email": "nobody@user.test", "password": "correct horse battery staple"}, 401)
        api("POST", "signin", {"email": "not an address", "password": "x"}, 401)
        signed, res = api("POST", "signin", {"email": " OWNER@user.test", "password": "correct horse battery staple"})
        cookies = "; ".join(c.split(";")[0] for c in res.headers.get_all("Set-Cookie"))
        admin = next(k for k in signed["keys"] if k["scope"] == "admin")
        platform = next(k for k in signed["keys"] if k["scope"] == "platform")
        as_admin = {"Cookie": cookies, "X-FayMail-Key": admin["key_id"]}
        overview = api("GET", "admin", headers=as_admin)[0]
        assert [p["email"] for p in overview["people"]] == ["owner@user.test", "someone@user.test"], overview["people"]
        assert admin["key_id"] not in [k["key_id"] for k in overview["keys"]]
        assert "admin.invited" in [a["action"] for a in overview["audit"]]
        call(ops, "DELETE", "admin/keys/" + admin["key_id"], status=404)
        listed = api("GET", "session", headers={"Cookie": cookies, "X-FayMail-Key": ""})[0]["keys"]
        assert sorted(k["scope"] for k in listed) == ["admin", "platform"]
        people = api("GET", "platform/identities", headers={"Cookie": cookies, "X-FayMail-Key": platform["key_id"]})[0]["data"]
        owner = next(p for p in people if p["email"] == "owner@user.test")
        assert owner["password_set"] and owner["last_sign_in_at"], people
        assert not next(p for p in people if p["email"] == "someone@user.test")["password_set"]
        # Inviting again adds nothing new.
        assert invite("owner@user.test", "--operator", "--tenant", tenant, "--print").returncode == 0
        assert len(api("GET", "admin", headers=as_admin)[0]["people"]) == 2
        print("PASS password sign-in opens the tenant and the console, and its keys stay out of the key list")

        for _ in range(10):
            api("POST", "signin", {"email": "owner@user.test", "password": "a wrong guess here"}, 401)
        api("POST", "signin", {"email": "owner@user.test", "password": "correct horse battery staple"}, 429)
        api("POST", "password/forgot", {"email": "nobody@user.test"}, 202)
        assert last_mail("nobody@user.test")[1] == 0
        api("POST", "password/forgot", {"email": "owner@user.test"}, 202)
        reset = link("owner@user.test", "password")
        assert reset != token and "choose a new" in last_mail("owner@user.test")[0]
        api("POST", "password", {"token": reset, "password": "a brand new passphrase"})
        # A new password ends the sessions that were open before it.
        api("GET", "admin", headers=as_admin, status=401)
        api("POST", "signin", {"email": "owner@user.test", "password": "correct horse battery staple"}, 401)
        api("POST", "signin", {"email": "owner@user.test", "password": "a brand new passphrase"})
        print("PASS lockout after ten wrong passwords, reset by email, and sessions end on a new password")
        team(ops, tenant)
        two_step(ops)
    finally:
        proc.terminate()
        proc.wait()

    bearer = {"Authorization": "Bearer " + ops}
    bad = sp.run([BIN, "api"], env={**os.environ, "FAY_KEY_SIGNIN": "maybe"}, capture_output=True, text=True, timeout=30)
    assert bad.returncode and "FAY_KEY_SIGNIN must be on or off" in bad.stderr
    proc = start(FAY_KEY_SIGNIN="off")
    try:
        assert api("GET", "info")[0]["key_signin"] is False
        assert sign_in_page() == set(), "key sign-in is off, so the page offers no API key"
        assert api("POST", "session", headers=bearer, status=403)[0]["error"] == "key_sign_in_off"
        platform_key = json.loads(cli("platform-key"))["token"]
        api("POST", "platform/session", headers={"Authorization": "Bearer " + platform_key}, status=403)
        call(ops, "GET", "admin")
        signed, res = api("POST", "signin", {"email": "owner@user.test", "password": "a brand new passphrase"})
        # An invited operator still opens the console, and its overview, with a password.
        cookies = "; ".join(c.split(";")[0] for c in res.headers.get_all("Set-Cookie"))
        console = next(k for k in signed["keys"] if k["scope"] == "platform")["key_id"]
        api("GET", "platform/overview", headers={"Cookie": cookies, "X-FayMail-Key": console})
    finally:
        proc.terminate()
        proc.wait()
    print("PASS FAY_KEY_SIGNIN=off refuses pasted keys but keeps the operator console, API keys and passwords working")


def exercise():
    # Self-hosted first: provision the operator's own mailbox for system mail.
    proc = start()
    try:
        assert api("GET", "info")[0]["mode"] == "self-hosted"
        api("POST", "signup", {"email": "x@user.test"}, 404)
        res, page = request("GET", "/")
        assert b"/app.js" in page
        ops = json.loads(cli("tenant-create", "Operator", "1000000"))["token"]
        claim = call(ops, "POST", "admin/domains", {"domain": "one.test"})
        Path("answer").write_text(json.dumps(claim["value"]) + "\n")
        call(ops, "POST", "admin/domains/one.test/verify")
        box = call(ops, "POST", "admin/mailboxes", {"address": "hello@one.test"})["mailbox_id"]
        call(ops, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})
        system = call(ops, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})["token"]
        call(ops, "PUT", "admin/quota", {"quota_bytes": 2000000})
    finally:
        proc.terminate()
        proc.wait()
    print("PASS self-hosted mode has no sign-up and serves the dashboard at the root")
    passwords(ops, system)

    proc = start(FAY_MODE="saas", FAY_PUBLIC_URL=PUBLIC + "/", FAY_SYSTEM_SEND_KEY=system, FAY_TRIAL_NOTICE_SECONDS="1",
                 FAY_HOLD_CHECK_SECONDS="1", FAY_PACK_CHECK_SECONDS="1")
    try:
        _, page = request("GET", "/")
        assert b"/landing.js" in page and b"/app.js" not in page
        _, app = request("GET", "/app")
        assert b"/app.js" in app
        info = api("GET", "info")[0]
        assert info["mode"] == "saas" and info["signups_open"] is False and info["trial_days"] == 14
        api("POST", "signup", {"email": "new@user.test"}, 403)
        # The owner's rule: no way to sign up shows while sign-ups are closed.
        assert sign_in_page() == {"Sign in with an API key"}
        # In hosted mode only the operator sets limits, even for tenants it made.
        for path, body in (("admin/quota", {"quota_bytes": 3000000}), ("admin/sending", {"daily_recipients": 5})):
            assert call(ops, "PUT", path, body, 403)["error"] == "managed_by_operator"
        # The self-hosted Server page shows the operator's setup, so hosted tenants don't get it.
        assert call(ops, "GET", "admin/server", None, 403)["error"] == "managed_by_operator"

        platform = json.loads(cli("platform-key"))
        assert platform["scope"] == "platform"
        bearer = {"Authorization": "Bearer " + platform["token"]}
        api("GET", "platform/settings", status=401)
        api("GET", "platform/settings", headers={"Authorization": "Bearer " + system}, status=401)
        call(ops, "GET", "platform/tenants", status=401)
        settings = api("PUT", "platform/settings", {"signups_open": True, "trial_days": 7}, headers=bearer)[0]
        assert settings["signups_open"] is True and settings["trial_days"] == 7
        api("PUT", "platform/settings", {"trial_days": 0, "free_enabled": False}, 400, bearer)
        api("PUT", "platform/settings", {"owner": "x"}, 422, bearer)
        assert api("GET", "info")[0]["trial"]["mailboxes"] == 5
        assert sign_in_page() == {"Sign up", "Sign in with an API key"}
        print("PASS platform keys configure sign-up and other keys are refused")

        card = {"name": "Paid", "price": "$3", "period": "a month", "features": ["5 addresses", "5 GiB"],
                "url": "https://example.test/buy", "highlight": True}
        for bad in [{"plans": [{**card, "url": "javascript:alert(1)"}]}, {"plans": [{**card, "url": "//evil.test"}]},
                    {"plans": [{**card, "name": ""}]}, {"plans": [card] * 5}, {"plans": [{**card, "features": ["x"] * 11}]},
                    {"legal_links": [{"label": "Terms", "url": "http://plain.test"}]}, {"plans_note": "x" * 301},
                    {"free_monthly_recipients": -1}]:
            api("PUT", "platform/settings", bad, 400, bearer)
        api("PUT", "platform/settings", {"plans": [{**card, "colour": "red"}]}, 422, bearer)
        saved = api("PUT", "platform/settings", {"plans": [card, {"name": "Free", "price": "$0", "features": []}],
            "plans_note": "Each recipient counts as one send.", "legal_links": [{"label": "Terms", "url": "/terms"}],
            "free_monthly_recipients": 1500}, headers=bearer)[0]
        assert saved["free_monthly_recipients"] == 1500 and len(saved["plans"]) == 2 and saved["send_only_addresses"] == 10
        info = api("GET", "info")[0]
        assert info["plans"][0]["url"] == "https://example.test/buy" and info["plans"][1]["highlight"] is False
        assert info["plans_note"].startswith("Each") and info["legal_links"] == [{"label": "Terms", "url": "/terms"}]
        assert info["free"]["monthly_recipients"] == 1500 and info["trial"]["monthly_recipients"] is None
        print("PASS plan cards, footer links and monthly allowances are validated and shown")

        api("POST", "signup", {"email": "not an address"}, 400)
        api("POST", "signup", {"email": " New@User.test "}, 202)
        token = link("new@user.test", "join")
        assert api("POST", "signup/link", {"token": token})[0] == {"email": "new@user.test", "has_password": False}
        api("POST", "signup/complete", {"token": token, "name": "", "password": "new company secret"}, 400)
        short = api("POST", "signup/complete", {"token": token, "name": "New Co", "password": "short"}, 400)[0]
        assert short["error"] == "password_too_short"
        api("POST", "signup/complete", {"token": token, "name": "New Co"}, 422)
        joined, res = api("POST", "signup/complete", {"token": token, "name": "New Co", "password": "new company secret"})
        session = cookie_of(res)
        [owner] = joined["keys"]
        assert owner["scope"] == "admin" and owner["tenant_id"] == joined["tenant_id"] and "token" not in joined, joined
        # Programs get admin keys later, from a signed-in owner who types the password again.
        mine = {"Cookie": session, "X-FayMail-Key": owner["key_id"]}
        assert api("POST", "admin/keys/admin", {"password": "a wrong guess here"}, 403, mine)[0]["error"] == "wrong_password"
        api("POST", "admin/keys/admin", {}, 422, mine)
        api("POST", "admin/keys/admin", {"password": "new company secret"}, 403, {**mine, "Authorization": "Bearer " + ops})
        pasted = {"Cookie": cookie_of(api("POST", "session", headers={"Authorization": "Bearer " + ops})[1]),
                  "X-FayMail-Key": call(ops, "GET", "me")["key_id"]}
        assert api("POST", "admin/keys/admin", {"password": "new company secret"}, 404, pasted)[0]["error"] == "not_a_person"
        api("POST", "admin/keys/admin", {"password": "new company secret"}, 401)
        made = api("POST", "admin/keys/admin", {"password": "new company secret"}, headers=mine)[0]
        admin = made["token"]
        assert made["scope"] == "admin" and made["tenant_id"] == joined["tenant_id"] and admin.startswith("fm_"), made
        assert call(admin, "GET", "admin")["tenant"]["name"] == "New Co"
        call(admin, "POST", "admin/keys/admin", {"password": "new company secret"}, 403)
        api("POST", "signup/complete", {"token": token, "name": "Again", "password": "new company secret"}, 410)
        api("POST", "signup/link", {"token": token}, 410)
        keys = api("GET", "session", headers={"Cookie": session, "X-FayMail-Key": owner["key_id"]})[0]["keys"]
        assert [k["tenant"] for k in keys] == ["New Co"]
        tenant = call(admin, "GET", "admin")["tenant"]
        assert tenant["plan"] == "trial" and tenant["max_mailboxes"] == 5 and tenant["owner_email"] == "new@user.test"
        assert [m["email"] for m in call(admin, "GET", "admin")["members"]] == ["new@user.test"]
        call(admin, "PUT", "admin/quota", {"quota_bytes": 10**12}, 403)
        call(admin, "PUT", "admin/sending", {"daily_recipients": 10**6}, 403)
        # The password signs in later; emailed sign-in links are gone.
        assert [k["tenant_id"] for k in signed_in("new@user.test", "new company secret")[0]] == [joined["tenant_id"]]
        api("POST", "signin/email", {"email": "new@user.test"}, 404)
        print("PASS sign-up by email link chooses a password and creates a trial account once; admin keys need the password again")

        api("POST", "signup", {"email": "new@user.test"}, 202)
        text, _ = last_mail("new@user.test")
        assert "already has one" in text and "Forgot password?" in text and "fl_" not in text
        # Someone who already signs in here confirms their password and keeps it.
        sql("DELETE FROM email_tokens WHERE email='owner@user.test'")  # earlier tests used its three links this hour
        api("POST", "signup", {"email": "owner@user.test"}, 202)
        token = link("owner@user.test", "join")
        assert api("POST", "signup/link", {"token": token})[0]["has_password"] is True
        api("POST", "signup/complete", {"token": token, "name": "Side Co", "password": "not my password"}, 403)
        side = api("POST", "signup/complete", {"token": token, "name": "Side Co", "password": "a brand new passphrase"})[0]
        assert "Side Co" in [k.get("tenant") for k in side["keys"]] and "platform" in [k["scope"] for k in side["keys"]], side
        assert "Side Co" in [k.get("tenant") for k in signed_in("owner@user.test", "a brand new passphrase")[0]]
        print("PASS existing-account notice, and an existing sign-in adds an account with its own password")

        tenants = api("GET", "platform/tenants", headers=bearer)[0]["tenants"]
        mine = next(t for t in tenants if t["tenant_id"] == joined["tenant_id"])
        assert mine["plan"] == "trial" and mine["mailboxes"] == 0
        assert next(t for t in tenants if t["name"] == "Operator")["plan"] is None
        path = "platform/tenants/" + joined["tenant_id"]
        api("PUT", path, {"max_domains": 1}, headers=bearer)
        call(admin, "POST", "admin/domains", {"domain": "two.test"})
        call(admin, "POST", "admin/domains", {"domain": "three.test"}, 403)
        api("PUT", path, {"plan": "gold"}, 400, bearer)
        api("PUT", path, {}, 400, bearer)
        api("PUT", "platform/tenants/" + "0" * 8 + "-0000-4000-8000-" + "0" * 12, {"suspended": True}, 404, bearer)
        api("PUT", path, {"suspended": True}, headers=bearer)
        call(admin, "GET", "admin", status=403)
        api("PUT", path, {"suspended": False}, headers=bearer)
        call(admin, "GET", "admin")
        print("PASS platform limits, suspension and tenant list")

        api("PUT", path, {"trial_ends_at": "2020-01-01T00:00:00Z"}, headers=bearer)
        api("PUT", path, {"trial_ends_at": "soon"}, 400, bearer)
        worker = sp.Popen([BIN, "maintain"])
        try:
            wait_for(lambda: call(admin, "GET", "admin")["tenant"]["plan"] == "free", 30)
        finally:
            worker.terminate()
            worker.wait()
        tenant = call(admin, "GET", "admin")["tenant"]
        assert tenant["quota_bytes"] == 104857600 and tenant["max_domains"] == 1 and tenant["monthly_recipients"] == 1500
        assert tenant["max_send_only"] == 10
        api("PUT", path, {"max_send_only": 0, "max_mailboxes": 5}, headers=bearer)
        call(admin, "POST", "admin/mailboxes", {"address": "codes@two.test", "receives": False}, 403)
        call(admin, "POST", "admin/mailboxes", {"address": "hello@two.test"}, 409)
        api("PUT", path, {"max_send_only": 1, "max_mailboxes": 0}, headers=bearer)
        call(admin, "POST", "admin/mailboxes", {"address": "codes@two.test", "receives": False}, 409)
        call(admin, "POST", "admin/mailboxes", {"address": "hello@two.test"}, 403)
        api("PUT", path, {"max_send_only": -1}, 400, bearer)
        listed = next(t for t in api("GET", "platform/tenants", headers=bearer)[0]["tenants"] if t["tenant_id"] == joined["tenant_id"])
        assert listed["max_send_only"] == 1 and listed["send_only"] == 0
        api("PUT", path, {"monthly_recipients": -5}, 400, bearer)
        api("PUT", path, {"monthly_recipients": 2000}, headers=bearer)
        listed = next(t for t in api("GET", "platform/tenants", headers=bearer)[0]["tenants"] if t["tenant_id"] == joined["tenant_id"])
        assert listed["monthly_recipients"] == 2000 and listed["sent_this_month"] == 0
        api("PUT", path, {"plan": "custom", "quota_bytes": 5 * 10**9, "max_mailboxes": None}, headers=bearer)
        tenant = call(admin, "GET", "admin")["tenant"]
        assert tenant["plan"] == "custom" and tenant["max_mailboxes"] is None and tenant["quota_bytes"] == 5 * 10**9
        print("PASS trial expiry moves to the free allowance and custom plans")

        challenge = next(d for d in call(admin, "GET", "admin")["domains"] if d["domain"] == "two.test")["challenge"]
        Path("answer").write_text(json.dumps(challenge) + "\n")
        call(admin, "POST", "admin/domains/two.test/verify")
        inbox = call(admin, "POST", "admin/mailboxes", {"address": "hello@two.test"})["mailbox_id"]
        operator_sending(admin, joined["tenant_id"], bearer)
        sender = call(admin, "POST", "admin/keys", {"mailbox_id": inbox, "scope": "mail:send"})["token"]
        reader = call(admin, "POST", "admin/keys", {"mailbox_id": inbox, "scope": "mail:read"})["token"]
        both = call(admin, "POST", "admin/keys", {"mailbox_id": inbox, "scope": "mail:read_send"})["token"]
        only = call(admin, "POST", "admin/keys", {"mailbox_id": inbox, "scope": "mail:reply"})["token"]
        api("PUT", "platform/settings", {"upgrade_url": "http://pay.example.test/"}, 400, bearer)
        api("PUT", "platform/settings", {"pause_grace_days": 400}, 400, bearer)
        configured = api("PUT", "platform/settings", {"free_enabled": False, "pause_grace_days": 30,
                                                      "upgrade_url": "https://pay.example.test/up?from=app"}, headers=bearer)[0]
        assert configured["pause_grace_days"] == 30 and configured["upgrade_url"].endswith("?from=app")
        api("PUT", path, {"plan": "trial"}, headers=bearer)
        before = last_mail("new@user.test")[1]
        soon = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 3 * 86400))
        api("PUT", path, {"trial_ends_at": soon}, headers=bearer)
        wait_for(lambda: last_mail("new@user.test")[1] == before + 1, 20)
        assert "ends on" in last_mail("new@user.test")[0] and "fl_" not in last_mail("new@user.test")[0]
        api("PUT", path, {"trial_ends_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 7200))}, headers=bearer)
        wait_for(lambda: last_mail("new@user.test")[1] == before + 2, 20)
        time.sleep(3)
        assert last_mail("new@user.test")[1] == before + 2
        send(sender, "Sent while on trial", 202)
        api("PUT", path, {"trial_ends_at": "2020-01-01T00:00:00Z"}, headers=bearer)
        worker = sp.Popen([BIN, "maintain"])
        try:
            wait_for(lambda: call(admin, "GET", "admin")["tenant"]["paused_at"] is not None, 30)
        finally:
            worker.terminate()
            worker.wait()
        tenant = call(admin, "GET", "admin")["tenant"]
        assert tenant["plan"] == "trial" and tenant["suspended_at"] is None
        wait_for(lambda: last_mail("new@user.test")[1] == before + 3, 20)
        assert "sending is paused" in last_mail("new@user.test")[0] and "Nothing is deleted" in last_mail("new@user.test")[0]
        me = call(admin, "GET", "me")["paused"]
        assert me["reading"] and me["upgrade_url"] == "https://pay.example.test/up?from=app&tenant=" + joined["tenant_id"], me
        keys, later = signed_in("new@user.test", "new company secret")
        assert api("GET", "session", headers={"Cookie": later, "X-FayMail-Key": keys[0]["key_id"]})[0]["keys"][0]["paused"]["reading"]
        call(admin, "POST", "admin/domains", {"domain": "four.test"}, 402)
        call(admin, "POST", "admin/keys", {"mailbox_id": inbox, "scope": "mail:send"}, 402)
        send(sender, "Paused", 402)
        call(sender, "GET", "send")
        # A key that does both may read on, and send no more.
        send(both, "Paused", 402)
        send(only, "Paused", 402)
        call(only, "POST", "mail/sync", {"last_email_id": "0"})
        call(both, "GET", "send")
        call(both, "POST", "mail/sync", {"last_email_id": "0"})
        call(reader, "GET", "mail")
        call(reader, "POST", "mail/sync", {"last_email_id": "0"})
        api("PUT", path, {"paused": False}, 400, bearer)
        sql(f"UPDATE tenants SET paused_until=now()-interval '1 minute' WHERE tenant_id='{joined['tenant_id']}'")
        call(reader, "GET", "mail", status=402)
        call(both, "GET", "mail", status=402)
        call(only, "GET", "mail", status=402)
        call(both, "GET", "send")
        assert call(reader, "GET", "me")["paused"]["reading"] is False
        call(admin, "GET", "admin")
        listed = next(t for t in api("GET", "platform/tenants", headers=bearer)[0]["tenants"] if t["tenant_id"] == joined["tenant_id"])
        assert listed["paused_at"] and listed["paused_until"]
        api("PUT", path, {"plan": "custom", "quota_bytes": 5 * 10**9}, headers=bearer)
        assert call(admin, "GET", "me")["paused"] is None
        call(reader, "GET", "mail")
        send(sender, "Upgraded", 202)
        api("PUT", path, {"paused": True}, headers=bearer)
        send(sender, "Paused again", 402)
        api("PUT", path, {"paused": False}, headers=bearer)
        send(sender, "Unpaused", 202)
        assert sql(f"SELECT count(*) FROM audit_events WHERE tenant_id='{joined['tenant_id']}' AND action='platform.trial_ended' AND subject='paused'") == "1"
        # Turning the free allowance on moves a paused trial to it and ends the pause.
        api("PUT", path, {"plan": "trial"}, headers=bearer)
        sql(f"""UPDATE tenants SET trial_ends_at=now()-interval '1 day',trial_notice=3,paused_at=now()-interval '1 day',
            paused_until=now()+interval '29 days',pause_notice=4,delete_after=now() WHERE tenant_id='{joined['tenant_id']}'""")
        send(sender, "Paused before free", 402)
        api("PUT", "platform/settings", {"free_enabled": True}, headers=bearer)
        worker = sp.Popen([BIN, "maintain"])
        try:
            wait_for(lambda: call(admin, "GET", "admin")["tenant"]["plan"] == "free", 30)
        finally:
            worker.terminate()
            worker.wait()
        tenant = call(admin, "GET", "admin")["tenant"]
        assert tenant["paused_at"] is None and tenant["paused_until"] is None, tenant
        assert call(admin, "GET", "me")["paused"] is None
        assert sql(f"SELECT pause_notice,delete_after IS NULL FROM tenants WHERE tenant_id='{joined['tenant_id']}'") == "0|t"
        send(sender, "Free after pause", 202)
        print("PASS a trial without a free allowance pauses: notices, reading grace, refusals and un-pausing")

        packs(bearer, admin, sender, inbox, joined["tenant_id"])
        deletion(bearer)
        holds(bearer, ops)

        opened, res = api("POST", "platform/session", headers=bearer)
        console = cookie_of(res)
        both = "; ".join([console, session])
        with_console = {"Cookie": both, "X-FayMail-Key": platform["key_id"]}
        scopes = sorted(k["scope"] for k in api("GET", "session", headers=with_console)[0]["keys"])
        assert scopes == ["admin", "platform"], scopes
        api("GET", "platform/tenants", headers=with_console)
        api("GET", "platform/tenants", headers={"Cookie": both}, status=401)
        api("GET", "admin", headers=with_console, status=401)
        cli("platform-key", "revoke", platform["key_id"])
        api("GET", "platform/settings", headers=bearer, status=401)
        api("GET", "platform/tenants", headers=with_console, status=401)
        _, res = api("GET", "session", headers=with_console)
        assert "Max-Age=0" in res.headers["Set-Cookie"]
        print("PASS platform console sessions and key revocation")
    finally:
        proc.terminate()
        proc.wait()



def operator_sending(admin, tenant, bearer):
    """In hosted mode the operator, not the tenant, sets providers and their callbacks."""
    relay = {"provider": "resend", "password": "synthetic"}
    for path, body in (("admin/relay", relay), ("admin/callbacks", {"provider": "ses", "topic_arn": "arn:aws:sns:us-east-1:1:x"})):
        assert call(admin, "PUT", path, body, 403)["error"] == "managed_by_operator"
    overview = call(admin, "GET", "admin")
    assert overview["sending_managed"] is True and overview["platform_sending"] is False and overview["relay"] is None
    base = f"platform/tenants/{tenant}"
    api("GET", f"{base}/sending", status=401)
    api("PUT", f"{base}/relay", relay, status=401, headers={"Authorization": "Bearer " + admin})
    unknown = "platform/tenants/00000000-0000-4000-8000-000000000000"
    api("PUT", f"{unknown}/relay", relay, status=404, headers=bearer)
    api("PUT", f"{base}/relay", {"provider": "resend", "password": "{env:PATH}"}, status=400, headers=bearer)
    assert api("GET", f"{base}/sending", headers=bearer)[0] == {"relay": None, "callbacks": [], "platform_sending": False, "forward_outside": False}
    api("PUT", f"{base}/relay", {**relay, "password": "first"}, headers=bearer)
    api("DELETE", f"{base}/relay", headers=bearer)
    api("DELETE", f"{base}/relay", status=404, headers=bearer)
    api("PUT", f"{base}/relay", relay, headers=bearer)
    topic = "arn:aws:sns:us-east-1:123456789012:events"
    made = api("PUT", f"{base}/callbacks", {"provider": "ses", "topic_arn": topic}, headers=bearer)[0]
    assert made == {"path": f"/v1/callbacks/ses/{tenant}"}, made
    seen = api("GET", f"{base}/sending", headers=bearer)[0]
    assert seen["relay"]["provider"] == "resend" and "password" not in json.dumps(seen), seen
    assert [(c["provider"], c["topic_arn"], c["path"]) for c in seen["callbacks"]] == [("ses", topic, made["path"])]
    assert call(admin, "GET", "admin")["relay"]["provider"] == "resend"
    actions = sql(f"SELECT string_agg(action||':'||coalesce(actor::text,'operator'),',' ORDER BY occurred_at) FROM audit_events "
                  f"WHERE tenant_id='{tenant}' AND action IN ('relay.updated','relay.removed','callback.updated')")
    assert actions == "relay.updated:operator,relay.removed:operator,relay.updated:operator,callback.updated:operator", actions
    # The operator can correct the owner's address; it stays unique and lower case.
    for bad in ("no-at-sign", "a b@c.test", "x@" + "d" * 260 + ".test"):
        api("PUT", f"platform/tenants/{tenant}", {"owner_email": bad}, status=400, headers=bearer)
    taken = sql(f"SELECT owner_email FROM tenants WHERE owner_email IS NOT NULL AND tenant_id<>'{tenant}' LIMIT 1")
    if taken:
        api("PUT", f"platform/tenants/{tenant}", {"owner_email": taken}, status=409, headers=bearer)
    before = sql(f"SELECT owner_email FROM tenants WHERE tenant_id='{tenant}'")
    changed = api("PUT", f"platform/tenants/{tenant}", {"owner_email": "New.Owner@Example.test"}, headers=bearer)[0]
    assert changed["owner_email"] == "new.owner@example.test", changed
    assert sql(f"SELECT subject FROM audit_events WHERE tenant_id='{tenant}' AND action='platform.updated' ORDER BY occurred_at DESC LIMIT 1") == '{"owner_email": "new.owner@example.test"}'
    api("PUT", f"platform/tenants/{tenant}", {"owner_email": before}, headers=bearer)
    server = api("GET", "platform/server", headers=bearer)[0]
    assert server["mode"] == "saas" and server["storage"]["backend"] == "local" and server["platform_sending"] is None, server
    api("GET", "platform/server", status=401)
    print("PASS hosted tenants see their provider; only the operator changes it and its callbacks")


def packs(bearer, admin, sender, inbox, tenant):
    """Budget packs: off until the operator offers them, only on a paid plan,
    and only with the consent of the account's owner. FayMail records packs;
    the operator's billing reads them."""
    path = f"platform/tenants/{tenant}"
    keys, cookies = signed_in("new@user.test", "new company secret")
    owner = {"Cookie": cookies, "X-FayMail-Key": next(k for k in keys if k["tenant_id"] == tenant)["key_id"]}
    month = "date_trunc('month',clock_timestamp() AT TIME ZONE 'UTC')::date"
    budget = call(admin, "GET", "admin/budget")
    assert budget["available"] is False and budget["cap"] is None and budget["role"] == "owner", budget
    assert api("PUT", "admin/budget", {"cap": 2, "consent": True}, 409, owner)[0]["error"] == "packs_unavailable"
    for bad in [{"packs_role": "anyone"}, {"pack_recipients": 0}, {"pack_storage_bytes": 1000},
                {"pack_recipients_price": "x" * 41}, {"packs_note": "x" * 301}]:
        api("PUT", "platform/settings", bad, 400, bearer)
    settings = api("PUT", "platform/settings", {"packs_enabled": True, "pack_recipients": 2, "pack_recipients_price": "$5",
                                                "pack_storage_bytes": 1048576, "packs_note": "See the terms."}, headers=bearer)[0]
    assert settings["packs_enabled"] and settings["pack_storage_price"] is None and settings["packs_role"] == "owner"
    # A paid plan only.
    api("PUT", path, {"plan": "free"}, headers=bearer)
    assert call(admin, "GET", "admin/budget")["available"] is False
    api("PUT", path, {"plan": "custom", "monthly_recipients": 10, "daily_recipients": 1000}, headers=bearer)
    sql(f"UPDATE tenants SET month_recipients=10,sent_month={month},sent_recipients=0 WHERE tenant_id='{tenant}'")
    budget = call(admin, "GET", "admin/budget")
    assert budget["available"] is True and "packs of 2 recipients (at $5 each)" in budget["consent_template"], budget
    send(sender, "Over the month", 429)
    print("PASS budget packs are off until the operator offers them, and only on a paid plan")

    # Only a person signed in to the dashboard, only the owner here, and only with consent.
    call(admin, "PUT", "admin/budget", {"cap": 2, "consent": True}, 403)
    assert api("PUT", "admin/budget", {"cap": 2}, 422, owner)[0]["error"] == "consent_required"
    api("PUT", "admin/budget", {"cap": 101, "consent": True}, 400, owner)
    call(admin, "POST", "admin/people", {"email": "second@user.test"})
    api("POST", "password", {"token": link("second@user.test", "password"), "password": "quiet harbour lamp"})
    keys, cookies = signed_in("second@user.test", "quiet harbour lamp")
    second = {"Cookie": cookies, "X-FayMail-Key": next(k for k in keys if k["tenant_id"] == tenant)["key_id"]}
    assert api("PUT", "admin/budget", {"cap": 2, "consent": True}, 403, second)[0]["error"] == "owner_only"
    set_to = api("PUT", "admin/budget", {"cap": 2, "consent": True}, headers=owner)[0]
    assert set_to["cap"] == 2 and set_to["by"] == "new@user.test" and set_to["used"] == 0, set_to
    assert "up to 2 packs a month" in set_to["consent"] and set_to["consent"].endswith("See the terms."), set_to
    # Only one price is set, so no worst case is promised.
    assert "{worst}" not in set_to["consent"] and "at most" not in set_to["consent"], set_to
    assert "turned on budget packs" in last_mail("new@user.test")[0]
    print("PASS only the owner, signed in, turns packs on, with consent recorded and the owner emailed")

    # Two packs of 2 recipients cover four sends past the limit; the fifth is refused.
    for n in "abcd":
        send(sender, f"Pack send {n}", 202)
    send(sender, "Past the cap", 429)
    assert call(admin, "GET", "admin/budget")["used"] == 2
    wait_for(lambda: "has used all 2 budget packs" in (last_mail("new@user.test")[0] or ""), 20)
    assert int(sql("SELECT count(*) FROM sends WHERE recipients=ARRAY['new@user.test'] AND content->>'subject' LIKE 'Budget packs added%'")) <= 1
    billed = api("GET", f"platform/packs?tenant={tenant}", headers=bearer)[0]
    assert [(p["kind"], p["amount"], p["price"]) for p in billed["packs"]] == [("recipients", 2, "$5")] * 2, billed
    assert api("GET", "platform/packs?month=2020-01", headers=bearer)[0]["packs"] == []
    api("GET", "platform/packs?month=2020-13", status=400, headers=bearer)
    call(admin, "GET", "platform/packs", status=401)
    print("PASS recipient packs cover sends past the monthly limit up to the cap, billing lists them, and the owner is told")

    # Storage: a full account takes a pack for new mail, within the cap.
    api("PUT", "platform/settings", {"pack_storage_price": "$2.50 a month"}, headers=bearer)
    assert call(admin, "GET", "admin/budget")["price_each"] == {"prefix": "$", "cents": 500}
    four = api("PUT", "admin/budget", {"cap": 4, "consent": True}, headers=owner)[0]
    assert "That is at most $20 a month." in four["consent"], four
    assert "changed the budget cap of your" in last_mail("new@user.test")[0] and "to 4 packs" in last_mail("new@user.test")[0]
    sql(f"UPDATE tenants SET used_bytes=quota_bytes WHERE tenant_id='{tenant}'")
    held = "7b1c2c1e-0000-4000-8000-00000000000a"
    sql(f"""INSERT INTO mail(tenant_id,mailbox_id,object_id,backend,state,size_bytes,checksum,envelope_from,metadata)
        VALUES('{tenant}','{inbox}','{held}','local','held',1000,sha256('x'::bytea),'a@b.test','{{}}')""")
    assert sql(f"SELECT fay_promote('{tenant}','{inbox}','{held}')") == "t"
    assert sql(f"SELECT pack_count,pack_bytes FROM tenants WHERE tenant_id='{tenant}'") == "3|1048576"
    # A new month renews what is still needed, within the cap. Past it, the
    # account is over its storage again: new mail is held, nothing deleted.
    sql(f"""UPDATE tenants SET pack_month=pack_month-interval '1 month',used_bytes=quota_bytes+5*1048576
        WHERE tenant_id='{tenant}'""")
    wait_for(lambda: sql(f"SELECT pack_month={month} FROM tenants WHERE tenant_id='{tenant}'") == "t", 20)
    assert sql(f"SELECT pack_count,pack_bytes FROM tenants WHERE tenant_id='{tenant}'") == f"4|{4 * 1048576}"
    assert sql(f"SELECT count(*) FROM budget_packs WHERE tenant_id='{tenant}' AND renewed") == "4"
    wait_for(lambda: "read-only for new mail" in (last_mail("new@user.test")[0] or ""), 20)
    assert "Nothing has been deleted" in last_mail("new@user.test")[0]
    assert int(sql(f"SELECT count(*) FROM mail WHERE tenant_id='{tenant}'")) >= 1
    held2 = "7b1c2c1e-0000-4000-8000-00000000000b"
    sql(f"""INSERT INTO mail(tenant_id,mailbox_id,object_id,backend,state,size_bytes,checksum,envelope_from,metadata)
        VALUES('{tenant}','{inbox}','{held2}','local','held',1000,sha256('y'::bytea),'a@b.test','{{}}')""")
    assert sql(f"SELECT fay_promote('{tenant}','{inbox}','{held2}')") == "f"
    print("PASS storage packs: added for new mail, renewed monthly within the cap, then held over quota with notice")

    # Off at once; the operator switch hides it again.
    off = api("PUT", "admin/budget", {"cap": None}, headers=owner)[0]
    assert off["cap"] is None and "turned off budget packs" in last_mail("new@user.test")[0]
    sql(f"UPDATE tenants SET used_bytes=1000,pack_bytes=0,month_recipients=0 WHERE tenant_id='{tenant}'")
    api("PUT", "platform/settings", {"packs_enabled": False}, headers=bearer)
    assert call(admin, "GET", "admin/budget")["available"] is False
    print("PASS turning packs off takes effect at once")


def deletion(bearer):
    """Deleting unpaid paused trials is opt-in. Owners hear before reading ends,
    30, 7 and 1 day before deletion, and once it is done."""
    api("PUT", "platform/settings", {"free_enabled": False}, headers=bearer)
    key = json.loads(cli("tenant-create", "Doomed", "1000000"))["token"]
    tenant = sql("SELECT tenant_id FROM tenants WHERE name='Doomed'")
    path = f"platform/tenants/{tenant}"
    owner = "gone@user.test"
    sql(f"UPDATE tenants SET owner_email='{owner}' WHERE tenant_id='{tenant}'")
    box, obj = "6f1c2c1e-0000-4000-8000-000000000001", "6f1c2c1e-0000-4000-8000-000000000002"
    sql(f"""INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES('{tenant}','gone.test','x',now());
        INSERT INTO mailboxes(tenant_id,mailbox_id,domain,address) VALUES('{tenant}','{box}','gone.test','me@gone.test');
        INSERT INTO mail(tenant_id,mailbox_id,object_id,backend,state,size_bytes,checksum,envelope_from,metadata)
        VALUES('{tenant}','{box}','{obj}','local','held',5,sha256('hello'),'a@b.test','{{}}');
        INSERT INTO suppressions(tenant_id,address,reason) VALUES('{tenant}','x@b.test','manual')""")
    stored = Path(f".local/objects/mail/{tenant}/{box}/{obj}.eml")
    stored.parent.mkdir(parents=True)
    stored.write_bytes(b"hello")

    # One statement, so the notice loop never sees a running trial to warn about.
    def pause(since, until):
        sql(f"""UPDATE tenants SET plan='trial',trial_ends_at=now()-interval '1 day',trial_notice=3,
            paused_at=now()-interval '{since} days',paused_until=now()+interval '{until} days' WHERE tenant_id='{tenant}'""")

    def mail(count, text):
        wait_for(lambda: last_mail(owner)[1] == count, 20)
        assert text in last_mail(owner)[0], last_mail(owner)

    # Off by default: only the warning that reading ends.
    pause(20, 3)
    mail(1, "its reading period ends")
    time.sleep(3)
    assert last_mail(owner)[1] == 1
    assert call(key, "GET", "me")["paused"]["deletes_at"] is None
    api("PUT", "platform/settings", {"delete_paused_days": 30}, 400, bearer)
    assert api("PUT", "platform/settings", {"delete_paused_days": 40}, headers=bearer)[0]["delete_paused_days"] == 40

    # The first warning gives at least 30 days, and paying cancels it.
    mail(2, "will be deleted on")
    assert sql(f"SELECT delete_after>now()+interval '29 days' FROM tenants WHERE tenant_id='{tenant}'") == "t"
    assert call(key, "GET", "me")["paused"]["deletes_at"]
    listed = next(t for t in api("GET", "platform/tenants", headers=bearer)[0]["tenants"] if t["tenant_id"] == tenant)
    assert listed["deletes_at"]
    api("PUT", path, {"plan": "custom"}, headers=bearer)
    assert sql(f"SELECT pause_notice,delete_after IS NULL FROM tenants WHERE tenant_id='{tenant}'") == "0|t"

    # Paused again: warnings at 30, 7 and 1 day, then deletion.
    pause(50, -20)
    mail(3, "will be deleted on")
    assert "deleted in 30 days" in sql(f"SELECT content->>'subject' FROM sends WHERE recipients=ARRAY['{owner}'] ORDER BY created_at DESC LIMIT 1")
    sql(f"UPDATE tenants SET delete_after=now()+interval '3 days' WHERE tenant_id='{tenant}'")
    mail(4, "will be deleted on")
    sql(f"UPDATE tenants SET delete_after=now()+interval '1 hour' WHERE tenant_id='{tenant}'")
    mail(5, "will be deleted on")
    assert "tomorrow" in sql(f"SELECT content->>'subject' FROM sends WHERE recipients=ARRAY['{owner}'] ORDER BY created_at DESC LIMIT 1")
    # Never sooner than a day after the last warning.
    sql(f"UPDATE tenants SET delete_after=now()-interval '1 minute' WHERE tenant_id='{tenant}'")
    worker = sp.Popen([BIN, "maintain"])
    try:
        time.sleep(3)
        assert sql(f"SELECT count(*) FROM tenants WHERE tenant_id='{tenant}'") == "1"
        sql(f"UPDATE tenants SET pause_noticed_at=now()-interval '2 days' WHERE tenant_id='{tenant}'")
        worker.terminate()
        worker.wait()
        worker = sp.Popen([BIN, "maintain"])
        wait_for(lambda: sql(f"SELECT count(*) FROM tenants WHERE tenant_id='{tenant}'") == "0", 30)
    finally:
        worker.terminate()
        worker.wait()
    assert not stored.exists()
    tables = sql("""SELECT string_agg(table_name,',') FROM information_schema.columns
        WHERE table_schema='public' AND column_name='tenant_id' AND table_name<>'deleted_tenants'""").split(",")
    assert "mail" in tables and "send_notices" in tables, tables
    for table in tables:
        assert sql(f"SELECT count(*) FROM {table} WHERE tenant_id='{tenant}'") == "0", table
    mail(6, "has been deleted with all its addresses and mail")
    assert sql(f"SELECT owner_email IS NULL AND notified_at IS NOT NULL FROM deleted_tenants WHERE tenant_id='{tenant}'") == "t"
    call(key, "GET", "me", status=401)
    api("PUT", "platform/settings", {"delete_paused_days": None, "free_enabled": True}, headers=bearer)
    print("PASS paused trials: reading-ends notice, opt-in deletion with 30/7/1-day warnings, cancel on payment, full removal")


def holds(bearer, ops):
    """Sending holds for bounces and complaints, operator holds, and the
    new-account ramp. All are off until the operator sets them."""
    # The ramp covers only accounts made after it is turned on.
    api("PUT", "platform/settings", {"ramp_days": 14, "ramp_daily_recipients": 2}, headers=bearer)
    assert call(ops, "GET", "admin")["daily_limit"] == 1000
    admin = json.loads(cli("tenant-create", "Sender", "1000000"))["token"]
    tenant = sql("SELECT tenant_id FROM tenants WHERE name='Sender'")
    path = f"platform/tenants/{tenant}"
    owner, ops = "sender@user.test", "ops@ops.test"
    sql(f"UPDATE tenants SET owner_email='{owner}' WHERE tenant_id='{tenant}'")
    box = "6f1c2c1e-0000-4000-8000-000000000003"
    sql(f"""INSERT INTO domains(tenant_id,domain,challenge,verified_at) VALUES('{tenant}','far.test','x',now());
        INSERT INTO mailboxes(tenant_id,mailbox_id,domain,address) VALUES('{tenant}','{box}','far.test','news@far.test')""")
    api("PUT", f"{path}/relay", {"provider": "resend", "password": "synthetic"}, headers=bearer)
    made = call(admin, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})
    key, key_id = made["token"], made["key_id"]

    # The ramp: a new account starts low until the operator lifts it.
    assert call(admin, "GET", "admin")["daily_limit"] == 2
    # Changing the first week's limit does not restart the ramp.
    api("PUT", "platform/settings", {"ramp_daily_recipients": 3}, headers=bearer)
    assert call(admin, "GET", "admin")["daily_limit"] == 3
    api("PUT", "platform/settings", {"ramp_daily_recipients": 2}, headers=bearer)
    send(key, "Ramp one", 202)
    send(key, "Ramp two", 202)
    send(key, "Ramp three", 429)
    listed = api("PUT", path, {"ramp_lifted": True}, headers=bearer)[0]
    assert listed["daily_limit"] == 1000 and listed["ramp_lifted"] is True
    send(key, "Ramp three", 202)
    api("PUT", "platform/settings", {"ramp_days": None}, headers=bearer)
    print("PASS new accounts ramp up until the operator lifts the ramp")

    def history(prefix, count):
        sql(f"""INSERT INTO sends(tenant_id,mailbox_id,key_id,idempotency_key,request_digest,recipients,status)
            SELECT '{tenant}','{box}','{key_id}','{prefix}'||n,sha256(('{prefix}'||n)::bytea),
            ARRAY['{prefix}'||n||'@far.test'],'accepted' FROM generate_series(1,{count}) n""")

    def event(prefix, numbers, kind, kind_type):
        names = ",".join(f"'{prefix}{n}'" for n in numbers)
        sql(f"""INSERT INTO send_events(tenant_id,provider,event_id,recipient,send_id,kind,occurred_at,reason)
            SELECT tenant_id,'ses','e-'||idempotency_key,recipients[1],send_id,'{kind}',now(),
            '{{"type":"{kind_type}"}}' FROM sends WHERE tenant_id='{tenant}' AND idempotency_key IN ({names})""")

    def held():
        return call(key, "GET", "me")["sending_held"]

    def mails(to):
        return int(sql(f"SELECT count(*) FROM sends WHERE recipients=ARRAY['{to}']"))

    def claimable():
        # Other queued mail waits, the claim is rolled back, and nothing is sent.
        return sql(f"""BEGIN; UPDATE sends SET next_attempt_at=now()+interval '1 day' WHERE status='queued';
            UPDATE sends SET next_attempt_at=now() WHERE tenant_id='{tenant}' AND status='queued';
            SELECT count(*) FROM fay_claim_send();""").splitlines()[-1]

    def next_send():
        return sql(f"""BEGIN; UPDATE sends SET next_attempt_at=now()+interval '1 day' WHERE status='queued' AND tenant_id<>'{tenant}';
            SELECT send FROM fay_claim_next(4,1000000,65536); ROLLBACK;""").splitlines()[-2]

    # Off by default, however bad the numbers.
    history("a", 60)
    event("a", [1, 2, 3, 4], "bounced", "permanent")
    time.sleep(3)
    assert held() is None
    api("PUT", "platform/settings", {"hold_bounce_percent": 100.5}, 400, bearer)
    api("PUT", "platform/settings", {"alert_email": "not an address"}, 400, bearer)
    settings = api("PUT", "platform/settings", {"hold_bounce_percent": 10, "hold_complaint_percent": 0.1,
                                                "alert_email": ops}, headers=bearer)[0]
    assert settings["hold_min_recipients"] == 50 and settings["hold_min_complaints"] == 2
    # 4 hard bounces and a soft one in 60 recipients is under 10%.
    event("a", [5], "bounced", "transient")
    time.sleep(3)
    assert held() is None
    api("PUT", "platform/settings", {"hold_bounce_percent": 4}, headers=bearer)
    wait_for(lambda: held() is not None, 20)
    hold = held()
    assert hold["reason"] == "bounces" and hold["bounces"] == 4 and hold["recipients"] == 60, hold
    # The first stage: normal mail waits, urgent sends go on.
    assert hold["urgent_allowed"] is True
    urgent = lambda idem, status=202: api("POST", "send", {"to": ["code@far.test"], "subject": idem, "text": "1", "priority": "urgent"},
        status, {"Authorization": "Bearer " + key, "Idempotency-Key": idem})[0]
    send(key, "While held", 403)
    code = urgent("code")["id"]
    assert claimable() == "0" and next_send() == code, next_send()
    wait_for(lambda: mails(owner) == 1 and mails(ops) == 1, 20)
    assert "4 of the 60 recipients" in last_mail(owner)[0], last_mail(owner)
    assert "sign-in codes, still go out" in last_mail(owner)[0]
    assert "4 hard bounces and 0 spam complaints out of 60 recipients" in last_mail(ops)[0], last_mail(ops)
    # 19 of 60 is far over twice the limit, but 20 bounces are needed.
    event("a", range(6, 21), "bounced", "permanent")
    time.sleep(3)
    assert held()["urgent_allowed"] is True and mails(ops) == 1
    event("a", [21], "bounced", "permanent")
    wait_for(lambda: "urgent_allowed" not in held(), 20)
    assert held()["reason"] == "bounces" and held()["bounces"] == 20, held()
    assert urgent("code-two", 403)["error"] == "sending_held"
    assert next_send() != code
    wait_for(lambda: mails(owner) == 2 and mails(ops) == 2, 20)
    assert "sending from Sender is held" in last_mail(owner)[0], last_mail(owner)
    print("PASS over the limit only normal mail waits, and at twice the limit with 20 bounces everything does")
    listed = next(t for t in api("GET", "platform/tenants", headers=bearer)[0]["tenants"] if t["tenant_id"] == tenant)
    assert listed["send_hold"]["reason"] == "bounces" and listed["sending"]["bounces"] == 20, listed
    print("PASS too many hard bounces hold sending, queued mail waits, and the owner and operator are told")

    # Releasing starts the count again, so the same bounces do not hold twice.
    # Two days on hold do not count towards the 24 hours a send may wait.
    sql(f"""UPDATE sends SET created_at=created_at-interval '2 days',expires_at=expires_at-interval '2 days' WHERE send_id='{code}';
        ALTER TABLE tenants DISABLE TRIGGER extend_held;
        UPDATE tenants SET send_held_at=send_held_at-interval '47 hours' WHERE tenant_id='{tenant}';
        ALTER TABLE tenants ENABLE TRIGGER extend_held""")
    left = lambda: float(sql(f"SELECT extract(epoch FROM expires_at-now())/3600 FROM sends WHERE send_id='{code}'"))
    assert left() < -23, left()
    api("PUT", path, {"send_held": False}, headers=bearer)
    assert 22.9 < left() < 23.1, left()
    assert held() is None
    assert claimable() != "0"
    send(key, "After release", 202)
    time.sleep(3)
    assert held() is None
    assert mails(ops) == 2
    # Many bounces that are not twice the limit stay in the first stage. The
    # operator can stop the rest, and a complaint rate over its limit does.
    history("c", 400)
    event("c", range(1, 25), "bounced", "permanent")
    wait_for(lambda: held() is not None, 20)
    assert held()["bounces"] == 24 and held()["urgent_allowed"] is True, held()
    api("PUT", path, {"send_held": True}, headers=bearer)
    assert held()["reason"] == "operator" and "urgent_allowed" not in held(), held()
    api("PUT", path, {"send_held": False}, headers=bearer)
    history("d", 60)
    event("d", range(1, 5), "bounced", "permanent")
    wait_for(lambda: held() is not None, 20)
    assert held()["urgent_allowed"] is True
    event("d", [5, 6], "complained", "abuse")
    wait_for(lambda: "urgent_allowed" not in held(), 20)
    assert held()["reason"] == "complaints", held()
    sql(f"UPDATE tenants SET send_hold=send_hold||'{{\"urgent_allowed\":true}}' WHERE tenant_id='{tenant}'")
    assert sql(f"SELECT fay_ses_status('{tenant}','DISABLED','bounce rate')") == "t"
    assert held()["reason"] == "provider" and "urgent_allowed" not in held(), held()
    sql(f"SELECT fay_ses_status('{tenant}','ENABLED',NULL)")
    assert held() is None
    print("PASS the operator, complaints and an SES pause turn the first stage into a full hold")
    time.sleep(3)
    sent_owner, sent_ops = mails(owner), mails(ops)

    # Complaints: 2 in 60 is over 0.1%, and the minimum of 2 is met.
    history("b", 60)
    event("b", [1], "complained", "abuse")
    event("b", [2], "complained", "not-spam")
    time.sleep(3)
    assert held() is None
    event("b", [3], "complained", "abuse")
    wait_for(lambda: held() is not None, 20)
    assert held()["reason"] == "complaints" and held()["complaints"] == 2, held()
    wait_for(lambda: mails(owner) == sent_owner + 1 and mails(ops) == sent_ops + 1, 20)
    assert "marked it as spam" in last_mail(owner)[0]
    # Released and held by the operator at once: the new hold gets its own
    # email, and no alert.
    api("PUT", path, {"send_held": False}, headers=bearer)
    api("PUT", path, {"send_held": True}, headers=bearer)
    assert held()["reason"] == "operator"
    wait_for(lambda: mails(owner) == sent_owner + 2, 20)
    assert "team has held sending" in last_mail(owner)[0]
    time.sleep(2)
    assert mails(ops) == sent_ops + 1
    api("PUT", path, {"send_held": False}, headers=bearer)
    send(key, "Released again", 202)
    # All accounts on the operator's own provider together: an alert, once a day.
    # This account sends through its own, so its bounces do not count.
    sent_ops = mails(ops)
    sql("INSERT INTO platform_relay(provider,region,configuration_set,version) VALUES('ses','eu-west-1','faymail-platform',gen_random_uuid())")
    time.sleep(3)
    assert mails(ops) == sent_ops
    api("PUT", path, {"send_held": True}, headers=bearer)
    saved = sql(f"WITH x AS (DELETE FROM relay_settings WHERE tenant_id='{tenant}' RETURNING *) SELECT row_to_json(x) FROM x")
    wait_for(lambda: mails(ops) == sent_ops + 1, 20)
    subject = sql(f"SELECT content->>'subject' FROM sends WHERE recipients=ARRAY['{ops}'] ORDER BY created_at DESC LIMIT 1")
    assert subject.startswith("URGENT: ") and "of all mail" in subject, subject
    time.sleep(3)
    assert mails(ops) == sent_ops + 1
    sql(f"INSERT INTO relay_settings SELECT * FROM json_populate_record(NULL::relay_settings,'{saved}'); DELETE FROM platform_relay")
    api("PUT", path, {"send_held": False}, headers=bearer)
    print("PASS the operator hears once a day when all accounts together bounce too much")
    api("PUT", "platform/settings", {"hold_bounce_percent": None, "hold_complaint_percent": None,
                                     "alert_email": None}, headers=bearer)
    print("PASS complaint holds, release resets the count, operator holds notify only the owner")


PAGES = ["/", "/pricing", "/docs", "/self-hosting"]
PRIVATE = ["/app", "/v1/info", "/u/wrong", "/o/wrong.gif", "/openapi.yaml", "/nothing-here"]


class Tags(html.parser.HTMLParser):
    """What a link preview or a crawler reads from the raw HTML, without scripts."""

    def __init__(self, raw):
        super().__init__()
        self.meta, self.link, self.count, self.text, self.data = {}, {}, collections.Counter(), {}, ""
        self.lang, self.hrefs, self.open = None, [], []
        self.feed(raw)

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        self.count[tag] += 1
        self.open = [tag, attrs.get("type")]
        if tag == "html":
            self.lang = attrs.get("lang")
        if tag == "meta" and (name := attrs.get("name") or attrs.get("property")):
            assert name not in self.meta, f"{name} twice"
            self.meta[name] = attrs["content"]
        if tag == "link":
            self.link[attrs["rel"]] = attrs["href"]
        if tag == "a":
            self.hrefs.append(attrs["href"])

    def handle_data(self, data):
        if self.open == ["script", "application/ld+json"]:
            self.data += data
        elif self.open[:1] != ["script"]:
            self.text.setdefault(self.open[0] if self.open else "", []).append(data)
            self.text.setdefault("all", []).append(data)


def words(text):
    return " ".join(text.replace("\xa0", " ").split())


def fetch(path, status=200):
    res, raw = request("GET", path, status=status)
    return res, raw.decode(errors="replace")


def public_pages():
    """The public pages in raw HTML, and what stays out of search results."""
    for env, problem in [({"FAY_INDEX": "on", "FAY_MODE": "self-hosted"}, "needs FAY_MODE=saas"), ({"FAY_INDEX": "yes"}, "must be on or off"),
                         ({"FAY_OWNER_URL": "https://parent.example"}, "needs FAY_OWNER_NAME"),
                         ({"FAY_SUPPORT_EMAIL": "nobody"}, "must be an email address"), ({"FAY_HOME_NOTE": "x" * 161}, "at most 160")]:
        bad = sp.run([BIN, "api"], env={**os.environ, "FAY_MODE": "saas", "FAY_PUBLIC_URL": PUBLIC, **env}, capture_output=True, text=True, timeout=30)
        assert bad.returncode and problem in bad.stderr, bad.stderr

    # A self-hosted server has no public page, and says so everywhere.
    proc = start()
    try:
        for path in ["/", *PRIVATE]:
            res = request("GET", path, status={"/": 200, "/app": 200, "/v1/info": 200, "/openapi.yaml": 200, "/o/wrong.gif": 200}.get(path, 404))[0]
            assert res.headers["X-Robots-Tag"] == "noindex", path
        assert Tags(fetch("/")[1]).meta["robots"] == "noindex"
        assert "Sitemap" not in fetch("/robots.txt")[1]
        for path in ["/pricing", "/sitemap.xml", "/llms.txt"]:
            fetch(path, 404)
    finally:
        proc.terminate()
        proc.wait()

    # Hosted but not opted in: pages work, with their own address, and stay out of search.
    sql("UPDATE platform_settings SET signups_open=false")
    hosted = {"FAY_MODE": "saas", "FAY_PUBLIC_URL": PUBLIC + "/", "FAY_PRODUCT_NAME": 'Post & "Co" <b>', "FAY_HOME_NOTE": "Made in <b>Here</b> & there",
              "FAY_OWNER_NAME": "Plain & Co"}
    proc = start(**hosted)
    try:
        for path in PAGES:
            res, raw = fetch(path)
            tags = Tags(raw)
            assert res.headers["X-Robots-Tag"] == tags.meta["robots"] == "noindex", path
            assert tags.link["canonical"] == PUBLIC + path and "<b>" not in raw
            json.loads(tags.data)
        raw = fetch("/")[1]
        assert "<dt>Run by</dt><dd>Plain &amp; Co</dd>" in raw
        company = next(n for n in json.loads(Tags(raw).data)["@graph"] if n["@type"] == "Organization")
        assert company["parentOrganization"] == {"@type": "Organization", "name": "Plain & Co"}
        assert Tags(fetch("/")[1]).meta["og:site_name"] == 'Post & "Co" <b>'
        text = words(" ".join(Tags(fetch("/")[1]).text["all"]))
        assert "Made in <b>Here</b> & there" in text and "New accounts are not open to everyone right now." in text and "mailto:" not in fetch("/")[1]
        fetch("/sitemap.xml", 404)
    finally:
        proc.terminate()
        proc.wait()
    print("PASS nothing is indexed by default, self-hosted or hosted, and pages carry this installation's address and name")

    platform = json.loads(cli("platform-key"))
    bearer = {"Authorization": "Bearer " + platform["token"]}
    proc = start(FAY_MODE="saas", FAY_PUBLIC_URL=PUBLIC + "/", FAY_INDEX="on", FAY_OWNER_NAME="Parent Co", FAY_OWNER_URL="https://parent.example/",
                 FAY_ACCESS="api,imap", FAY_IMAP_HOST="mail.example.test",
                 FAY_SUPPORT_EMAIL="help@example.test")
    try:
        api("PUT", "platform/settings", {"signups_open": False, "free_enabled": True, "plans_note": "Prices in US dollars.", "plans": [
            {"name": "Free", "price": "$0", "period": "for 1 month", "features": ["3 addresses", "300 MB storage"], "button": "Start free"},
            {"name": "Business", "price": "$3", "period": "a month", "features": ["5 addresses", "3 domains"], "button": "Choose", "url": "https://pay.example/buy"}],
            "legal_links": [{"label": "Terms", "url": PUBLIC + "/legal/terms.html"}, {"label": "Privacy", "url": "/legal/privacy.html"},
                            {"label": "Status", "url": "https://status.example/"}]}, headers=bearer)
        seen, table = set(), []
        for path in PAGES:
            res, raw = fetch(path)
            tags = Tags(raw)
            title, description = tags.text["title"][0], tags.meta["description"]
            assert res.headers["Cache-Control"] == "no-cache, no-transform", "a proxy would rewrite addresses"
            assert res.headers["X-Robots-Tag"] is None and tags.meta["robots"].startswith("index"), path
            assert 30 <= len(title) <= 60 and 100 <= len(description) <= 160, (title, description)
            assert title not in seen and description not in seen
            seen |= {title, description}
            assert (tags.lang, tags.count["h1"], tags.count["title"]) == ("en", 1, 1), path
            url = PUBLIC + path
            assert tags.link["canonical"] == tags.meta["og:url"] == url
            assert (tags.meta["og:title"], tags.meta["og:description"]) == (tags.meta["twitter:title"], tags.meta["twitter:description"]) == (title, description)
            assert (tags.meta["og:type"], tags.meta["og:site_name"], tags.meta["twitter:card"]) == ("website", "FayMail", "summary_large_image")
            image = tags.meta["og:image"]
            assert image == tags.meta["twitter:image"] and image.startswith(PUBLIC + "/og-") and tags.meta["og:image:alt"]
            res, raw_image = request("GET", image.removeprefix(PUBLIC))
            size = struct.unpack(">II", raw_image[16:24])
            assert raw_image[:8] == b"\x89PNG\r\n\x1a\n" and size == (1200, 630) == (int(tags.meta["og:image:width"]), int(tags.meta["og:image:height"]))
            assert res.headers["Content-Type"] == "image/png" and len(raw_image) < 300_000
            request("GET", tags.link["icon"])
            assert request("GET", tags.link["apple-touch-icon"])[1][:4] == b"\x89PNG"
            # Structured data says only what the page shows, and offers nothing.
            text = words(" ".join(tags.text["all"]))
            data = json.loads(tags.data)
            kinds = {node["@type"]: node for node in data["@graph"]}
            assert {"Organization", "WebSite", "WebPage"} <= set(kinds)
            assert kinds["Organization"]["parentOrganization"] == {"@type": "Organization", "name": "Parent Co", "url": "https://parent.example/"}
            assert not re.search(r'"(offers|aggregateRating|review)"', tags.data)
            for q in kinds.get("FAQPage", {}).get("mainEntity", []):
                assert words(q["name"]) in text and words(q["acceptedAnswer"]["text"]) in text, q
            assert ("FAQPage" in kinds) == (path in ("/", "/pricing")) and ("SoftwareApplication" in kinds) == (path == "/")
            # Sign-ups are closed: no way in, and no invitation to try.
            assert tags.count["form"] == 0 and not re.search("sign up|start free|get started|choose business", text, re.I), path
            assert not [h for h in tags.hrefs if "pay.example" in h or "#signup" in h], tags.hrefs
            table.append((path, title, description))
        home = words(" ".join(Tags(fetch("/")[1]).text["all"]))
        for fact in ["Free is $0 for 1 month, Business is $3 a month. Prices in US dollars.", "300 MB storage", "Access is by invitation", "Parent Co", "Outlook"]:
            assert fact in home, fact
        assert "mailto:help@example.test" in Tags(fetch("/")[1]).hrefs and "write to help@example.test" in fetch("/pricing")[1]
        assert "mail.example.test" in fetch("/docs")[1] and PUBLIC + "/v1/send" in fetch("/docs")[1]
        for path, status in zip(PRIVATE, (200, 200, 404, 200, 200, 404)):
            assert request("GET", path, status=status)[0].headers["X-Robots-Tag"] == "noindex", path
        assert Tags(fetch("/app")[1]).meta["robots"] == "noindex"
        assert fetch("/u/wrong", 404)[0].headers["Cache-Control"] == "no-store, no-transform"
        assert request("GET", "/v1/info")[0].headers["Cache-Control"] == "no-store"
        # The sitemap lists the public pages and the policies on this site, and nothing else.
        listed = re.findall("<loc>(.*?)</loc>", fetch("/sitemap.xml")[1])
        assert listed == [PUBLIC + p for p in [*PAGES, "/legal/terms.html", "/legal/privacy.html"]], listed
        robots = fetch("/robots.txt")[1]
        assert f"Sitemap: {PUBLIC}/sitemap.xml" in robots and "Disallow: /app" not in robots, robots
        llms = fetch("/llms.txt")[1]
        assert llms.startswith("# FayMail\n\n> ") and "by invitation" in llms and PUBLIC + "/docs" in llms
        if SHOTS:
            Path(SHOTS, "pages.md").write_text("| Page | Title | Description |\n|---|---|---|\n" + "".join(f"| {' | '.join(row)} |\n" for row in table))
            Path(SHOTS, "llms.txt").write_text(llms)
        look()

        def free_mentions():
            """Every use of the word that is not about the open source software or a trial."""
            found = []
            for path in [*PAGES, "/llms.txt", "/v1/info"]:
                raw = re.sub(r"for free under the MIT licence|server for free|software is free|free to run yourself|free trial", "", fetch(path)[1])
                found += [(path, m) for m in re.findall(r"(?i)\bfree\b(?!\"\s*:\s*null)|\$0|300 MB", raw)]
            return found
        assert {"/", "/pricing", "/llms.txt", "/v1/info"} <= {path for path, _ in free_mentions()}
        # Without a free allowance, nothing public speaks of one.
        api("PUT", "platform/settings", {"free_enabled": False}, headers=bearer)
        assert free_mentions() == [], free_mentions()
        assert "Business is $3 a month." in fetch("/pricing")[1] and fetch("/pricing")[1].count("<article") == 1
        look("no-free-")
        # The operator still has the card, and it returns with the allowance.
        saved = json.loads(sql("SELECT plans FROM platform_settings"))
        assert [p["name"] for p in saved] == ["Free", "Business"]
        # The same without cards of the operator's own.
        api("PUT", "platform/settings", {"plans": []}, headers=bearer)
        assert free_mentions() == [], free_mentions()
        api("PUT", "platform/settings", {"plans": saved, "free_enabled": True}, headers=bearer)
        assert free_mentions()
        api("PUT", "platform/settings", {"signups_open": True}, headers=bearer)
        opened = Tags(fetch("/")[1])
        assert opened.count["form"] == 1 and "https://pay.example/buy" in opened.hrefs
    finally:
        proc.terminate()
        proc.wait()
    print("PASS every public page has its tags, image, plans and answers in raw HTML; private pages are noindex; a free plan that is off is never mentioned; nothing offers sign-up while it is closed")


def look(prefix=""):
    """The pages in a browser: no sideways scrolling, script errors or policy violations."""
    from playwright.sync_api import sync_playwright
    problems = []
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
        try:
            page = browser.new_page()
            page.on("console", lambda m: problems.append(m.text) if m.type == "error" else None)
            page.on("pageerror", lambda e: problems.append(str(e)))
            for scheme in ("light", "dark"):
                page.emulate_media(color_scheme=scheme)
                for width in (1280, 390):
                    page.set_viewport_size({"width": width, "height": 820})
                    for path in PAGES:
                        page.goto(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}{path}")
                        if page.evaluate("document.documentElement.scrollWidth > document.documentElement.clientWidth"):
                            problems.append(f"{path} scrolls sideways at {width}")
                        if SHOTS:
                            page.screenshot(path=f"{SHOTS}/{prefix}{path[1:] or 'home'}-{scheme}-{width}.png", full_page=True)
        finally:
            browser.close()
    assert problems == [], problems


def signup_invites():
    """One address may sign up while sign-up is closed, and nobody can tell which."""
    def command(*args, ok=True):
        done = sp.run([BIN, "signup-invite", *args], env={**os.environ, "FAY_MODE": "saas", "FAY_PUBLIC_URL": PUBLIC}, capture_output=True, text=True)
        assert (done.returncode == 0) == ok, done
        return done.stdout.strip()

    def create(address):
        found = re.fullmatch(PUBLIC + r"/app#/invite/(fl_[0-9a-f]{64})", command("create", address))
        return found.group(1), sql(f"SELECT invite_id FROM signup_invites WHERE email='{address.lower()}' ORDER BY created_at DESC LIMIT 1")

    def ask(address, token=None, status=403):
        # Each address may ask three times an hour and each client ten.
        sql("DELETE FROM email_tokens")
        body, res = api("POST", "signup", {"email": address, **({"invite": token} if token else {})}, status, {"X-Forwarded-For": f"203.0.113.{next(clients)}"})
        return body, sorted(k for k in res.headers.keys() if k != "Date")

    clients = iter(range(1, 250))
    proc = start()
    try:
        # The stand-in for dig knows other domains only.
        Path("dig").write_text("#!/bin/sh\ncat answer\n")
        system = json.loads(cli("tenant-create", "System 38", "1000000"))["token"]
        Path("answer").write_text(json.dumps(call(system, "POST", "admin/domains", {"domain": "system38.test"})["value"]) + "\n")
        call(system, "POST", "admin/domains/system38.test/verify")
        box = call(system, "POST", "admin/mailboxes", {"address": "hi@system38.test"})["mailbox_id"]
        call(system, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})
        sender = call(system, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})["token"]
    finally:
        proc.terminate()
        proc.wait()
    links = [{"label": "Terms", "url": "/legal/terms.html"}, {"label": "Privacy", "url": "https://example.test/privacy"}]
    sql(f"UPDATE platform_settings SET signups_open=false,trial_days=14,legal_links='{json.dumps(links)}'")
    proc = start(FAY_MODE="saas", FAY_PUBLIC_URL=PUBLIC, FAY_SYSTEM_SEND_KEY=sender)
    try:
        token, first = create("Guest@Invited.test")
        assert token not in sql("SELECT string_agg(i::text,'') FROM signup_invites i")
        closed = ask("someone@else.test")
        assert closed[0] == {"error": "signups_closed"}
        # Invited without the invite, made up, malformed, and for another address.
        for address, used in [("guest@invited.test", None), ("guest@invited.test", "fl_" + "0" * 64), ("guest@invited.test", "x"),
                              ("someone@else.test", token)]:
            assert ask(address, used) == closed, address
        ended, _ = create("late@invited.test")
        sql("UPDATE signup_invites SET expires_at=now()-interval '1 second' WHERE email='late@invited.test'")
        gone, gone_id = create("gone@invited.test")
        command("revoke", gone_id)
        command("revoke", gone_id, ok=False)
        replaced, _ = create("twice@invited.test")
        kept, _ = create("twice@invited.test")
        assert ask("late@invited.test", ended) == ask("gone@invited.test", gone) == ask("twice@invited.test", replaced) == closed
        assert sql("SELECT count(*) FROM sends WHERE recipients::text LIKE '%invited.test%'") == "0"

        # Revoked or expired after the email went out: the link makes no account.
        for change in ["revoked_at=now()", "expires_at=now()-interval '1 second'"]:
            ask("twice@invited.test", kept, 202)
            late = link("twice@invited.test", "join")
            sql(f"UPDATE signup_invites SET {change} WHERE email='twice@invited.test'")
            api("POST", "signup/complete", {"token": late, "name": "No", "password": "a long enough phrase"}, 410)
            sql("UPDATE signup_invites SET revoked_at=NULL,expires_at=now()+interval '1 day' WHERE email='twice@invited.test'")

        from playwright.sync_api import sync_playwright
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
            page = browser.new_page()
            page.goto(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/app#/invite/{token}")
            policies = page.get_by_role("navigation", name="Policies")
            assert [a.get_attribute("href") for a in policies.get_by_role("link").all()] == ["/legal/terms.html", "https://example.test/privacy"]
            page.get_by_label("Your email").fill("someone@else.test")
            page.get_by_role("button", name="Continue").click()
            page.get_by_text("This invite does not work for that address").wait_for()
            if SHOTS:
                page.screenshot(path=f"{SHOTS}/signup-invite.png")
            page.get_by_label("Your email").fill("guest@invited.test")
            page.get_by_role("button", name="Continue").click()
            page.get_by_text("Check your inbox").wait_for()
            sql("UPDATE platform_settings SET legal_links='[]'")
            page.reload()
            page.get_by_label("Your email").wait_for()
            assert policies.count() == 0
            browser.close()
        joined = api("POST", "signup/complete", {"token": link("guest@invited.test", "join"), "name": "Guest", "password": "a long enough phrase"})[0]
        tenant = joined["tenant_id"]
        assert sql(f"SELECT plan||' '||(trial_ends_at>now()+interval '13 days') FROM tenants WHERE tenant_id='{tenant}'") == "trial true"
        assert sql(f"SELECT subject FROM audit_events WHERE tenant_id='{tenant}' AND action='tenant.invite_used'") == first
        # Used once, also when the account is gone again.
        assert ask("guest@invited.test", token) == closed
        sql(f"UPDATE tenants SET owner_email=NULL WHERE tenant_id='{tenant}'")
        assert ask("guest@invited.test", token) == closed
        shown = command("list")
        assert f"{first} guest@invited.test used" in shown and tenant in shown and f"{gone_id} gone@invited.test revoked" in shown, shown
        assert "late@invited.test expired" in shown and "twice@invited.test waiting" in shown and "fl_" not in shown, shown
        command("revoke", first, ok=False)
        command("create", "not an address", ok=False)
        assert api("GET", "info")[0]["signups_open"] is False
    finally:
        proc.terminate()
        proc.wait()
    print("PASS an invite lets one address sign up once while sign-up is closed, and every other answer is the same")


def checks():
    cli("migrate")
    exercise()
    public_pages()
    signup_invites()


if __name__ == "__main__":
    prepare()
    run(False, checks)
