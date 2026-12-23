"""Domain setup in two steps: the record list, what DNS has, the reminder email
and the Domains page. DNS answers come from a stand-in for dig. No live service.

FAY_SHOTS=<dir> saves screenshots."""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import time
import urllib.error

from playwright.sync_api import expect, sync_playwright

from dashboard import Pages
from foundation import BIN, call, cli, prepare, run, zone
from sending import sql
from transport import wait_for

SHOTS = os.environ.get("FAY_SHOTS")
expect.set_options(timeout=25000)  # the page looks again every 15 seconds
MX = "mx.faymail.test"
KEYS = ["k1", "k2", "k3"]
DKIM = {("CNAME", f"{k}._domainkey.shop.test"): [f"{k}.dkim.amazonses.com."] for k in KEYS}


class Api:
    def __init__(self):
        self.process = None

    def start(self, **env):
        self.process = sp.Popen([BIN, "api"], env={**os.environ, **env})

        def up():
            try:
                call("bad", "GET", "me", status=401)
                return True
            except urllib.error.URLError:
                return False
        wait_for(up)

    def stop(self):
        if self.process:
            self.process.terminate()
            self.process.wait()


def account(domain, owner=None):
    key = json.loads(cli("tenant-create", domain, "5000000"))["token"]
    tenant = call(key, "GET", "me")["tenant_id"]
    if owner:
        sql(f"UPDATE tenants SET owner_email='{owner}' WHERE tenant_id='{tenant}'")
    return key, tenant


def verify(key, domain):
    claim = call(key, "POST", "admin/domains", {"domain": domain})
    Path("answer").write_text(json.dumps(claim["value"]) + "\n")
    return claim["value"]



def by_use(answer, use):
    return [r for r in answer["records"] if r["use"] == use]


def the_list(shop):
    challenge = verify(shop, "shop.test")
    zone({})
    first = call(shop, "GET", "admin/domains/shop.test/records")
    assert (first["setup"], first["sending_by"], first["sending"]) == ("verify", "service", None), first
    [own] = by_use(first, "ownership")
    assert (own["name"], own["value"], own["step"], own["found"]) == ("_faymail.shop.test", challenge, 1, False), own
    [listed] = call(shop, "GET", "admin")["domains"]
    plain = [{k: v for k, v in r.items() if k not in ("found", "current")} for r in first["records"]]
    assert listed["records"] == plain and listed["spf"] == first["spf"], (listed, plain)
    call(shop, "POST", "admin/domains/shop.test/verify")
    # Verified, but the platform has not made the sending records yet: not done.
    now = call(shop, "GET", "admin/domains/shop.test/records")
    assert now["setup"] == "records" and not by_use(now, "sending") and not by_use(now, "ownership"), now
    sql("UPDATE domains SET ses_dkim=ARRAY['k1','k2','k3'],ses_state='pending' WHERE domain='shop.test'")
    zone({("CNAME", "k1._domainkey.shop.test"): ["K1.dkim.amazonses.com."], ("CNAME", "k2._domainkey.shop.test"): ["old.example.test."],
          ("CNAME", "k3._domainkey.shop.test"): None, ("MX", "shop.test"): ["1 old-mail.test."],
          ("TXT", "shop.test"): ['"v=spf1 include:other.test ~all"', '"unrelated"'], ("TXT", "_dmarc.shop.test"): ['"v=DMARC1\\; p=reject"']})
    now = call(shop, "GET", "admin/domains/shop.test/records")
    assert [r["found"] for r in by_use(now, "sending")] == [True, False, None], now
    assert by_use(now, "sending")[1]["current"] == ["old.example.test."], now
    assert by_use(now, "policy")[0]["found"] and by_use(now, "policy")[0]["current"] == ["v=DMARC1; p=reject"], now
    assert by_use(now, "receiving")[0]["found"] is False and by_use(now, "receiving")[0]["current"] == ["1 old-mail.test."], now
    assert now["spf"].startswith("SPF: not needed") and now["spf_current"] == ["v=spf1 include:other.test ~all"], now
    # Another name of the same server receives here too; one elsewhere is still named.
    zone({("MX", "shop.test"): ["5 mail.old-name.test.", "10 elsewhere.test."], ("A", MX): ["192.0.2.1"], ("AAAA", MX): ["2001:db8::1"],
          ("A", "mail.old-name.test"): ["192.0.2.1"], ("A", "elsewhere.test"): ["192.0.2.9"], ("TXT", "_dmarc.shop.test"): ['"v=DMARC1; p=reject"']})
    time.sleep(10.2)  # answers are kept for ten seconds
    [mx] = by_use(call(shop, "GET", "admin/domains/shop.test/records"), "receiving")
    assert mx["found"] is True and mx["current"] == ["10 elsewhere.test."], mx
    # Half elsewhere is not this server, and without an answer nobody knows.
    base = {("A", MX): ["192.0.2.1"], ("MX", "shop.test"): ["5 mail.old-name.test."], ("TXT", "_dmarc.shop.test"): ['"v=DMARC1; p=reject"']}
    for there, wanted in [(["192.0.2.1", "192.0.2.9"], False), (None, None)]:
        zone({**base, ("A", "mail.old-name.test"): there})
        time.sleep(10.2)
        [mx] = by_use(call(shop, "GET", "admin/domains/shop.test/records"), "receiving")
        assert mx["found"] is wanted and mx["current"] == ["5 mail.old-name.test."], mx
    print("PASS one list in two steps, each record found, missing, different or unknown when DNS fails; SPF not asked for")

    # A parent's DMARC policy covers a subdomain. Another account sees nothing.
    verify(shop, "news.shop.test")
    answer = call(shop, "GET", "admin/domains/news.shop.test/records")
    assert by_use(answer, "policy")[0]["found"] is True, answer
    sql("DELETE FROM domains WHERE domain='news.shop.test'")
    other, _ = account("other.test")
    call(other, "GET", "admin/domains/shop.test/records", status=404)
    # Platform Resend: its own SPF record on a subdomain is needed, one on the domain is not.
    sql("""UPDATE domains SET resend_state='pending', resend_records='[{"type":"TXT","name":"resend._domainkey.shop.test","value":"p=KEY"},
        {"type":"MX","name":"send.shop.test","value":"feedback.test","priority":10},
        {"type":"TXT","name":"send.shop.test","value":"v=spf1 include:amazonses.com ~all"}]' WHERE domain='shop.test'""")
    zone({("TXT", "resend._domainkey.shop.test"): ['"p=K" "EY"'], ("MX", "send.shop.test"): ["10 feedback.test."],
          ("TXT", "send.shop.test"): ['"v=spf1 include:amazonses.com -all"']})
    now = call(shop, "GET", "admin/domains/shop.test/records")
    assert [r["found"] for r in by_use(now, "sending")] == [True] * 3 and "all you need" in now["spf"], now
    sql("UPDATE domains SET resend_state=NULL, resend_records=NULL WHERE domain='shop.test'")
    print("PASS a parent's DMARC counts, accounts see only their own domains, and Resend's records are compared")


def reminder(shop, tenant):
    told = lambda: sql("SELECT coalesce(string_agg(content::text,'|'),'') FROM sends WHERE recipients[1]='owner@shop.test'")
    zone({})
    time.sleep(3)
    assert told() == "", "nobody is reminded in the first hour"
    zone(DKIM)
    sql("UPDATE domains SET verified_at=now()-interval '2 hours' WHERE domain='shop.test'")
    time.sleep(3)
    assert told() == "", "all records are there, so there is nothing to ask for"
    # One name server does not answer, for a record that may well be there.
    zone({**dict(list(DKIM.items())[:1]), ("CNAME", "k3._domainkey.shop.test"): None})
    time.sleep(3)
    assert told() == "", "without an answer from DNS nobody is told that a record is missing"
    assert sql("SELECT setup_noticed_at IS NULL FROM domains WHERE domain='shop.test'") == "t", "it is looked at again"
    zone({})
    wait_for(lambda: told())
    text = told()
    assert "One step left for shop.test" in text and "k3.dkim.amazonses.com" in text and "_dmarc.shop.test" in text, text
    assert "grey cloud" in text and "SPF: not needed" in text and f"#/admin/{tenant}/domains" in text and "_faymail" not in text, text
    time.sleep(3)
    assert sql("SELECT count(*) FROM sends WHERE recipients[1]='owner@shop.test'") == "1"
    # Removed and added again, it is still the same domain: no second email.
    row = "tenant_id,domain,challenge,verified_at,ses_dkim,ses_state"
    sql(f"CREATE TABLE again AS SELECT {row} FROM domains WHERE domain='shop.test'; DELETE FROM domains WHERE domain='shop.test';"
        f"INSERT INTO domains({row}) SELECT {row} FROM again; DROP TABLE again; UPDATE domains SET ses_dkim=ARRAY['k1','k2','k9'] WHERE domain='shop.test'")
    wait_for(lambda: sql("SELECT setup_noticed_at IS NOT NULL FROM domains WHERE domain='shop.test'") == "t")
    assert sql("SELECT count(*) FROM sends WHERE recipients[1]='owner@shop.test'") == "1"
    old, _ = account("old.test", "owner@old.test")
    call(old, "GET", "me")
    sql("""INSERT INTO domains(tenant_id,domain,challenge,verified_at,ses_dkim,ses_state)
        SELECT tenant_id,'old.test','x',now()-interval '30 days',ARRAY['a','b','c'],'pending' FROM tenants WHERE owner_email='owner@old.test'""")
    time.sleep(3)
    assert sql("SELECT count(*) FROM sends WHERE recipients[1]='owner@old.test'") == "0"
    print("PASS one reminder per domain, after an hour, only while records are missing, never for old domains")


def page_flow(p, dark):
    owner, tenant = account("Florist " + ("dark" if dark else "light"))
    name = "flowers-dark.test" if dark else "flowers.test"
    browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
    context = browser.new_context(color_scheme="dark" if dark else "light")
    context.grant_permissions(["clipboard-read", "clipboard-write"])
    page = context.new_page()
    page.set_default_timeout(20000)
    view = Pages(page, SHOTS)
    mode = "dark" if dark else "light"

    def show(label):
        if view.shots:
            expect(page.locator('#toasts > *')).to_have_count(0)
        # Tall enough for the whole page: its content scrolls inside.
        for size in ((1280, 1500), (390, 2200)):
            view.show(f"{label}-{mode}", size=size)
        page.set_viewport_size({"width": 1280, "height": 1000})

    try:
        zone({})
        page.goto(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/app")
        page.get_by_role("button", name="Sign in with an API key").click()
        page.get_by_label("API key").fill(owner)
        page.get_by_role("button", name="Sign in", exact=True).last.click()
        expect(page.get_by_role("heading", name="Finish setting up")).to_be_visible()
        expect(page.get_by_text("Add the records that let a domain send")).to_be_visible()
        view.go(f"#/admin/{tenant}/domains")
        page.get_by_label("Domain", exact=True).fill(name)
        page.get_by_role("button", name="Add domain").click()
        card = page.locator(f"[data-domain='{name}']")
        expect(card.get_by_text("Step 1 of 2")).to_be_visible()
        expect(card.locator("[aria-current=step]")).to_contain_text("Verify domain")
        expect(card.locator("[data-use=ownership] [data-state]")).to_have_text("Not found yet")
        expect(card.locator("[data-use=policy]")).to_have_count(0)
        show("1-verify")
        challenge = card.locator("[data-use=ownership] .code").nth(1).text_content()
        Path("answer").write_text(json.dumps(challenge) + "\n")
        card.get_by_role("button", name="Verify").click()
        # Step 2 opens by itself, first without the sending records.
        expect(card.get_by_text("Step 2 of 2")).to_be_visible()
        expect(card.get_by_text("Getting the sending records ready")).to_be_visible()
        expect(page.locator("[data-setup-banner]")).to_contain_text(f"One step left for {name}")
        sql(f"UPDATE domains SET ses_dkim=ARRAY['k1','k2','k3'],ses_state='pending' WHERE domain='{name}'")
        expect(card.locator("[data-use=sending]")).to_have_count(3)
        expect(card.locator("[data-use=sending] [data-state]").first).to_have_text("Not found yet")
        expect(card.locator("[data-use=policy] [data-state]")).to_have_text("Not found yet")
        expect(card.locator("[data-spf]")).to_contain_text("SPF: not needed")
        expect(card.locator("[data-use=receiving]")).to_contain_text("Priority")
        assert card.locator("[data-use=receiving] .code").all_text_contents() == [name, "10", MX]
        expect(card.locator("[data-note]")).to_contain_text("DNS only (grey cloud)")
        expect(card.locator("[data-use=policy]")).to_contain_text("Only if the domain has none yet")
        show("2-records")
        card.locator("[data-use=sending]").first.get_by_role("button", name="Copy").first.click()
        assert page.evaluate("navigator.clipboard.readText()") == f"k1._domainkey.{name}"
        page.get_by_role("button", name="Copy for AI").click()
        wait_for(lambda: "Bearer" in page.evaluate("navigator.clipboard.readText()"))
        copied = page.evaluate("navigator.clipboard.readText()")
        for wanted in ("step 2 of 2", f"k1._domainkey.{name}", f"_dmarc.{name}", "SPF: not needed", f"priority 10, value {MX} ", "grey cloud", "There may be only one"):
            assert wanted in copied, (wanted, copied)
        # Some are found, and the domain has DMARC and SPF of its own: nothing to add there.
        found = {("CNAME", f"{k}._domainkey.{name}"): [f"{k}.dkim.amazonses.com."] for k in KEYS}
        some = dict(list(found.items())[:2])
        policy = {("TXT", f"_dmarc.{name}"): ['"v=DMARC1; p=quarantine"'], ("TXT", name): ['"v=spf1 include:other.test ~all"'], ("MX", name): ["1 old-mail.test."]}
        zone({**some, **policy})
        expect(card.locator("[data-use=sending] [data-state]").first).to_have_text("Found")
        expect(card.locator("[data-use=sending] [data-state]").last).to_have_text("Not found yet")
        expect(card.locator("[data-use=policy]")).to_contain_text("Keep it and add nothing.")
        expect(card.locator("[data-use=policy]").get_by_text("Only if")).to_be_hidden()
        expect(card.locator("[data-use=policy]").get_by_role("button", name="Copy")).to_have_count(0)
        expect(card.locator("[data-spf]")).to_contain_text("It has one now: v=spf1 include:other.test ~all")
        expect(card.locator("[data-use=receiving]")).to_contain_text("Mail goes to old-mail.test now")
        show("3-some-found")
        view.go(f"#/admin/{tenant}/overview")
        expect(page.locator("[data-setup-banner]")).to_contain_text(f"One step left for {name}")
        show("4-overview")
        page.locator("[data-setup-banner]").get_by_role("link", name="Add the records").click()
        expect(card.get_by_text("Step 2 of 2")).to_be_visible()
        # Sending is verified while the page is open.
        zone({**found, **policy, ("MX", name): [f"10 {MX}."]})
        sql(f"UPDATE domains SET ses_state='verified' WHERE domain='{name}'")
        expect(card.get_by_text("Can send")).to_be_visible()
        expect(page.locator("[data-setup-banner]")).to_have_count(0)
        expect(page.locator("#toasts")).to_contain_text("can send mail now")
        expect(card.locator("summary").first).to_have_text("DNS records: all found")
        expect(card.locator("[data-records]")).to_be_hidden()
        show("5-done")
        view.go(f"#/admin/{tenant}/overview")
        expect(page.get_by_role("heading", name="Finish setting up")).to_be_visible()
        expect(page.locator("[data-setup-banner]")).to_have_count(0)
        assert view.problems == [], view.problems
    except BaseException:
        page.screenshot(path=(SHOTS or ".") + "/domains-failure.png", full_page=True)
        raise
    browser.close()


def checks():
    smtp = Path("platform-smtp.json")
    smtp.write_text(json.dumps({"username": "AKIAPLATFORM", "password": "synthetic"}))
    smtp.chmod(0o600)
    os.environ.update(FAY_PLATFORM_SES_REGION="us-west-2", FAY_PLATFORM_SES_CONFIGURATION_SET="faymail-platform",
                      FAY_PLATFORM_SES_SMTP_FILE=str(smtp.resolve()), FAY_MX_HOST=MX, FAY_SETUP_NOTICE_SECONDS="1",
                      FAY_PUBLIC_URL=f"http://127.0.0.1:{os.environ['FAY_API_PORT']}")
    cli("migrate")
    # The stand-in answers for every domain here.
    Path("dig").write_text("#!/bin/sh\ncat answer\n")
    api = Api()
    try:
        api.start()
        system, home = account("system.test")
        box = "6f1c2c1e-0000-4000-8000-000000000038"
        sql(f"""INSERT INTO platform_relay(version,region,configuration_set,provider) VALUES(gen_random_uuid(),'us-west-2','faymail-platform','ses');
            INSERT INTO domains(tenant_id,domain,challenge,verified_at,ses_dkim,ses_state) VALUES('{home}','system.test','x',now(),ARRAY['a','b','c'],'verified');
            INSERT INTO mailboxes(tenant_id,mailbox_id,domain,address) VALUES('{home}','{box}','system.test','hello@system.test')""")
        sender = call(system, "POST", "admin/keys", {"mailbox_id": box, "scope": "mail:send"})["token"]
        api.stop()
        api.start(FAY_SYSTEM_SEND_KEY=sender)
        shop, tenant = account("shop.test", "owner@shop.test")
        the_list(shop)
        reminder(shop, tenant)
        with sync_playwright() as p:
            page_flow(p, False)
            page_flow(p, True)
        print("PASS the page leads from verifying to the records, says what is missing and ends when sending is on")
    finally:
        api.stop()


if __name__ == "__main__":
    prepare()
    run(False, checks)
