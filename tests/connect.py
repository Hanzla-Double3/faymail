"""Domain Connect: discovery, signed links, the return, limits and the Domains page.

A fake DNS provider answers over TLS on loopback. No real provider is contacted
and nothing is submitted or published.
"""
import base64
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import ssl
import subprocess as sp
import threading
import urllib.error
import urllib.parse
import urllib.request

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding
from playwright.sync_api import expect, sync_playwright

from dashboard import SHOTS, Pages
from foundation import BIN, call, cli, prepare, run, zone
from inbox import provision
from sending import openssl, sql
from transport import ALICE, wait_for

PROVIDER_ID = "connect.example"
SUPPORTED = {"verify", "send-ses", "dmarc", "receive"}


class Provider:
    """A DNS provider's Domain Connect endpoints."""

    def __init__(self):
        self.settings = []

    @contextmanager
    def serve(self):
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=Synthetic CA",
                "-keyout", "ca.key", "-out", "ca.pem")
        Path("ext").write_text("subjectAltName=DNS:localhost")
        openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", "tls.key", "-out", "tls.csr")
        openssl("x509", "-req", "-days", "2", "-in", "tls.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-extfile", "ext", "-out", "tls.pem")
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def answer(self, code, body=None):
                data = json.dumps(body).encode() if body is not None else b""
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                parts = self.path.split("?")[0].strip("/").split("/")
                if parts[:2] == ["dc", "v2"] and parts[-1] == "settings":
                    outer.settings.append(parts[2])
                    if parts[2] == "huge.test":
                        return self.answer(200, {"providerName": "x" * 70000})
                    return self.answer(200, {"providerId": "exampledns", "providerName": "ExampleDNS",
                                             "providerDisplayName": "Example DNS", "urlSyncUX": outer.url + "/ux",
                                             "urlAPI": outer.url + "/api"})
                if parts[:4] == ["api", "v2", "domainTemplates", "providers"] and parts[4] == PROVIDER_ID:
                    return self.answer(200 if parts[6] in SUPPORTED else 404, {})
                self.answer(404)

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.daemon_threads = True
        tls = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        tls.load_cert_chain("tls.pem", "tls.key")
        server.socket = tls.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.host = f"localhost:{server.server_address[1]}"
        self.url = "https://" + self.host
        yield self
        server.shutdown()


def fake_dns(provider):
    """_domainconnect names point at the fake provider; _faymail answers come from files."""
    Path("dig").write_text(f"""#!/bin/sh
case "$6" in
  _domainconnect.one.test.|_domainconnect.shop.test.|_domainconnect.huge.test.|_domainconnect.many*.test.) echo '"{provider.host}/dc"' ;;
  _domainconnect.*) ;;
  _faymail.*) name=${{6#_faymail.}}; cat "answer-$name" 2>/dev/null || cat answer ;;
  *) exit 1 ;;
esac
""")
    Path("dig").chmod(0o700)


def verified(admin, domain):
    challenge = call(admin, "POST", "admin/domains", {"domain": domain})["value"]
    Path(f"answer-{domain}.").write_text(json.dumps(challenge) + "\n")
    call(admin, "POST", f"admin/domains/{domain}/verify")


def raw_get(path):
    """A GET that does not follow redirects."""
    class Stay(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *args):
            return None
    try:
        res = urllib.request.build_opener(Stay).open(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}{path}", timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    return res.status, res.headers


def public_key():
    lines = [line for line in cli("domain-connect", "key").splitlines() if line.startswith("p=")]
    assert len(lines) > 1 and all(line.split(",")[1] == "a=RS256" for line in lines), lines
    assert [int(line.split(",")[0][2:]) for line in lines] == list(range(1, len(lines) + 1))
    der = base64.b64decode("".join(line.split(",d=")[1] for line in lines))
    return serialization.load_der_public_key(der)


def check_link(link, key, service, domain):
    path, query = link.split("?", 1)
    assert path.endswith(f"/ux/v2/domainTemplates/providers/{PROVIDER_ID}/services/{service}/apply"), path
    signed, rest = query.split("&sig=")
    sig, keyhost = rest.split("&key=")
    assert keyhost == "_dck1"
    key.verify(base64.b64decode(urllib.parse.unquote(sig)), signed.encode(), padding.PKCS1v15(), hashes.SHA256())
    fields = dict(urllib.parse.parse_qsl(signed))
    assert fields["domain"] == domain and fields["redirect_uri"] == os.environ["FAY_PUBLIC_URL"] + "/v1/domain-connect/return", fields
    return fields


def exercise(provider):
    key = public_key()
    templates = cli("domain-connect", "templates")
    names = [line for line in templates.splitlines() if line.endswith(".json")]
    assert names == [f"{PROVIDER_ID}.{s}.json" for s in ("verify", "send-ses", "send-resend", "dmarc", "receive")], names
    assert '"syncRedirectDomain": "127.0.0.1"' in templates and '"syncPubKeyDomain": "connect.example"' in templates
    print("PASS templates and the public key are printed for the operator, under the configured provider id")

    a, *_ = provision("one.test", ALICE)
    tenant = call(a, "GET", "me")["tenant_id"]
    call(a, "POST", "admin/domains", {"domain": "shop.test"})
    offer = call(a, "GET", "admin/domains/shop.test/connect")
    assert offer["provider"] == "Example DNS" and set(offer["links"]) == {"verify"}, offer
    fields = check_link(offer["links"]["verify"], key, "verify", "shop.test")
    challenge = next(d for d in call(a, "GET", "admin")["domains"] if d["domain"] == "shop.test")["challenge"]
    assert fields["challenge"] == challenge
    # The provider is asked once a day per domain.
    call(a, "GET", "admin/domains/shop.test/connect")
    assert provider.settings.count("shop.test") == 1, provider.settings
    # Sending records once the platform has DKIM tokens; MX only once verified.
    sql("UPDATE domains SET ses_dkim=ARRAY['k1','k2','k3'],ses_state='pending' WHERE domain='one.test'")
    offer = call(a, "GET", "admin/domains/one.test/connect")
    assert set(offer["links"]) == {"send", "receive"}, offer
    fields = check_link(offer["links"]["send"], key, "send-ses", "one.test")
    assert (fields["dkim1"], fields["dkim3"]) == ("k1", "k3"), fields
    assert check_link(offer["links"]["receive"], key, "receive", "one.test")["mx"] == "mx.faymail.test"
    sql("UPDATE domains SET ses_state='verified' WHERE domain='one.test'")
    assert set(call(a, "GET", "admin/domains/one.test/connect")["links"]) == {"receive"}
    # DMARC only when DNS surely has none; without an answer it is not offered.
    zone({})
    offer = call(a, "GET", "admin/domains/one.test/connect")
    assert set(offer["links"]) == {"dmarc", "receive"}, offer
    check_link(offer["links"]["dmarc"], key, "dmarc", "one.test")
    zone({("TXT", "_dmarc.one.test"): ['"v=DMARC1; p=reject"']})
    assert set(call(a, "GET", "admin/domains/one.test/connect")["links"]) == {"receive"}
    # Resend's records need a template the provider does not have here.
    sql("UPDATE domains SET ses_dkim=NULL,ses_state=NULL,resend_state='pending',resend_records="
        "'[{\"type\":\"TXT\",\"name\":\"resend._domainkey\",\"value\":\"p=K\"},{\"type\":\"MX\",\"name\":\"send\",\"value\":\"feedback-smtp.eu-west-1.amazonses.com\"}]'"
        " WHERE domain='one.test'")
    assert set(call(a, "GET", "admin/domains/one.test/connect")["links"]) == {"receive"}
    print("PASS discovery through _domainconnect, signed links per template, cached for a day, MX only once verified")

    # No Domain Connect record, a provider without the templates, or a reply over 64 KB: nothing offered.
    for name in ("plain.test", "huge.test"):
        call(a, "POST", "admin/domains", {"domain": name})
        assert call(a, "GET", f"admin/domains/{name}/connect") == {"provider": None, "links": {}}
    # New lookups are limited per account; cached ones are not.
    for n in range(6):
        call(a, "POST", "admin/domains", {"domain": f"many{n}.test"})
        call(a, "GET", f"admin/domains/many{n}.test/connect")
    call(a, "POST", "admin/domains", {"domain": "many9.test"})
    assert call(a, "GET", "admin/domains/many9.test/connect", status=429)["error"] == "too_many_lookups"
    call(a, "GET", "admin/domains/shop.test/connect")
    reader = call(a, "POST", "admin/keys", {"mailbox_id": provision_mailbox(a), "scope": "mail:read"})["token"]
    call(reader, "GET", "admin/domains/shop.test/connect", status=403)
    call(a, "GET", "admin/domains/missing.test/connect", status=404)
    print("PASS no offer without a record, templates or a small reply; ten new lookups an hour; admins only")

    # The return leads to the account's Domains page, whatever the provider adds.
    state = fields_state(offer)
    status, headers = raw_get(f"/v1/domain-connect/return?state={urllib.parse.quote(state)}&error=access_denied")
    assert status == 303 and headers["Location"] == f"/app#/admin/{tenant}/domains/connected/one.test", (status, dict(headers))
    assert headers["Referrer-Policy"] == "no-referrer"
    bad = state[:10] + ("A" if state[10] != "A" else "B") + state[11:]
    for query in (f"state={urllib.parse.quote(bad)}", "state=", ""):
        status, headers = raw_get(f"/v1/domain-connect/return?{query}")
        assert status == 303 and headers["Location"] == "/app#/expired", (query, dict(headers))
    print("PASS the return trusts only its signed state and leads back to the Domains page")
    return a, tenant


def fields_state(offer):
    return dict(urllib.parse.parse_qsl(offer["links"]["receive"].split("?", 1)[1]))["state"]


def provision_mailbox(admin):
    return next(m for m in call(admin, "GET", "admin")["mailboxes"] if m["address"] == ALICE)["mailbox_id"]


def browse(a, tenant):
    base = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/"
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
        page = browser.new_page()
        page.set_default_timeout(8000)
        view = Pages(page, SHOTS)
        try:
            signed_in(page, view, a, tenant)
        except BaseException:
            page.screenshot(path=(SHOTS or ".") + "/connect-failure.png")
            raise
        browser.close()
    print("PASS the Domains page offers the provider's button, keeps the records, moves MX separately and checks on return")


def signed_in(page, view, a, tenant):
    base = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/"
    if True:
        page.goto(base)
        page.get_by_role("button", name="Sign in with an API key").click()
        page.get_by_label("API key").fill(a)
        page.get_by_role("button", name="Sign in", exact=True).last.click()
        expect(page.get_by_role("heading", name="Finish setting up")).to_be_visible()
        view.go(f"#/admin/{tenant}/domains")
        card = page.locator("li", has_text="shop.test")
        link = card.get_by_role("link", name="Set up at Example DNS")
        expect(link).to_have_attribute("href", re.compile(r"^https://localhost:\d+/ux/v2/domainTemplates/.*/verify/apply\?"))
        expect(card.get_by_text("Or add them yourself")).to_be_visible()
        expect(card.get_by_text("_faymail.shop.test")).to_be_hidden()
        expect(page.locator("li", has_text="plain.test").get_by_text("_faymail.plain.test")).to_be_visible()
        expect(page.locator("li", has_text="one.test").get_by_role("link", name="Move mail at Example DNS")).to_be_visible()
        # The inbound MX belongs to that step, after the sending records, not in their list.
        one = page.locator("li", has_text="one.test")
        expect(one.locator('[data-inbound="true"]')).to_have_count(0)
        expect(one.get_by_text("resend._domainkey")).to_be_visible()
        # The catch-all setting, when shown, stays last.
        assert one.evaluate("""li => {
            const last = li.lastElementChild, move = last.matches('[data-catch-all]') ? last.previousElementSibling : last;
            return move.textContent.startsWith('Move incoming mail');
        }""")
        page.locator("li", has_text="shop.test").scroll_into_view_if_needed()
        view.show("connect-offer")
        page.set_viewport_size({"width": 390, "height": 780})
        page.locator("li", has_text="shop.test").evaluate("e => e.scrollIntoView()")
        view.show("connect-offer", size=(390, 780))
        page.set_viewport_size({"width": 1280, "height": 820})
        page.locator("li", has_text="one.test").scroll_into_view_if_needed()
        view.show("connect-mx")
        # Back from the provider, which has now added the record.
        challenge = next(d for d in call(a, "GET", "admin")["domains"] if d["domain"] == "shop.test")["challenge"]
        view.go(f"#/admin/{tenant}/domains/connected/shop.test")
        expect(page.get_by_text("Checking the records Example DNS added")).to_be_visible()
        view.show("connect-return")
        Path("answer-shop.test.").write_text(json.dumps(challenge) + "\n")
        expect(page.locator("#toasts")).to_contain_text("Domain verified", timeout=20000)
        expect(page.locator("li", has_text="shop.test").get_by_text("Verified", exact=True)).to_be_visible()
        assert page.evaluate("location.hash") == f"#/admin/{tenant}/domains"
        assert view.problems == [], view.problems


def checks():
    with Provider().serve() as provider:
        fake_dns(provider)
        openssl("genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", "dc.pem")
        os.environ.update(FAY_DOMAIN_CONNECT_ID=PROVIDER_ID, FAY_DOMAIN_CONNECT_KEY_FILE=str(Path("dc.pem").resolve()),
                          FAY_PUBLIC_URL=f"http://127.0.0.1:{os.environ['FAY_API_PORT']}", FAY_MX_HOST="mx.faymail.test",
                          SSL_CERT_FILE=str(Path("ca.pem").resolve()), FAY_NOTIFY_PRIVATE_HOSTS=provider.host)
        cli("migrate")
        Path("dc.pem").chmod(0o644)
        refused = sp.run([BIN, "api"], capture_output=True, text=True, timeout=30)
        assert refused.returncode and "chmod 600" in refused.stderr, refused.stderr
        Path("dc.pem").chmod(0o600)
        missing = sp.run([BIN, "api"], env={**os.environ, "FAY_PUBLIC_URL": ""}, capture_output=True, text=True, timeout=30)
        assert missing.returncode and "needs FAY_PUBLIC_URL" in missing.stderr, missing.stderr
        print("PASS the key file must be private, and Domain Connect needs the public URL")
        api = sp.Popen([BIN, "api"])
        try:
            def up():
                try:
                    call("bad", "GET", "me", status=401)
                    return True
                except urllib.error.URLError:
                    return False
            wait_for(up)
            a, tenant = exercise(provider)
            browse(a, tenant)
        finally:
            api.terminate()
            api.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
