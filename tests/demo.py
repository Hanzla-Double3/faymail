"""Record the README demo from synthetic data: python3 tests/demo.py

Needs ffmpeg. Writes docs/images/demo.gif, about 30 seconds long."""
import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile
import time

from playwright.sync_api import expect, sync_playwright

from dashboard import Pages
from foundation import BIN, call, cli, prepare, run
from screenshots import DOMAIN, OUT, fill
from transport import wait_for


def record():
    dig = Path("dig")
    dig.write_text(dig.read_text().replace("_faymail.two.test.)", f"_faymail.{DOMAIN}.|_faymail.orders.{DOMAIN}.)"))
    cli("migrate")
    procs = [sp.Popen([BIN, "receive"]), sp.Popen([BIN, "api"])]
    videos = tempfile.mkdtemp()
    try:
        base = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}"
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists() and not sp.call([BIN, "health"], stderr=sp.DEVNULL))
        admin, box, reader, sender = fill()
        tenant = call(admin, "GET", "me")["tenant_id"]
        size = {"width": 1280, "height": 720}
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
            context = browser.new_context(viewport=size, record_video_dir=videos, record_video_size=size, locale="en-GB")
            opened = time.monotonic()
            page = context.new_page()
            view = Pages(page, None)
            page.goto(base)
            # Signing in with three keys is set-up; the recording is trimmed to start after it.
            for key, label in ((admin, "Sign in"), (reader, "Add key"), (sender, "Add key")):
                if key != admin:
                    view.go("#/signin")
                page.get_by_label("API key").fill(key)
                page.get_by_role("button", name=label, exact=True).click()
                expect(page.get_by_label("API key")).to_have_count(0)
            view.show("overview", f"#/admin/{tenant}/overview", (1280, 720))
            page.mouse.move(1270, 710)
            start = time.monotonic() - opened

            def pause(seconds):
                page.wait_for_timeout(int(seconds * 1000))

            pause(3.5)
            view.show("inbox", f"#/mail/{box}/inbox", (1280, 720))
            pause(2)
            page.get_by_text("Question about order 2214").first.click()
            expect(page.get_by_role("button", name="Show formatting")).to_be_visible()
            pause(3)
            page.get_by_role("link", name="Reply", exact=True).click()
            message = page.get_by_label("Message", exact=True)
            message.click()
            page.keyboard.press("Control+Home")
            page.keyboard.type("Hi Mira, the atlas ships separately and arrives on Friday.", delay=35)
            pause(1)
            page.get_by_role("button", name="Send", exact=True).click()
            page.wait_for_url("**/sent/**")
            pause(3)
            view.show("domains", f"#/admin/{tenant}/domains", (1280, 720))
            pause(3.5)
            view.show("sending", f"#/admin/{tenant}/sending", (1280, 720))
            pause(3)
            view.show("mailbox", f"#/admin/{tenant}/mailboxes/{box}", (1280, 720))
            pause(3)
            page.emulate_media(color_scheme="dark")
            view.show("dark", f"#/mail/{box}/inbox/8", (1280, 720))
            pause(3)
            end = time.monotonic() - opened
            assert view.problems == [], view.problems
            video = page.video.path()
            context.close()
            browser.close()
        OUT.mkdir(parents=True, exist_ok=True)
        palette = Path(videos) / "palette.png"
        trim = ["-ss", f"{start:.2f}", "-t", f"{end - start:.2f}", "-i", str(video)]
        scale = "fps=12,scale=960:-1:flags=lanczos"
        sp.run(["ffmpeg", "-loglevel", "error", "-y", *trim, "-vf", f"{scale},palettegen=stats_mode=diff", str(palette)], check=True)
        sp.run(["ffmpeg", "-loglevel", "error", "-y", *trim, "-i", str(palette), "-lavfi",
                f"{scale}[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle", str(OUT / "demo.gif")], check=True)
        print(f"Wrote {OUT / 'demo.gif'}: {end - start:.1f} seconds, {(OUT / 'demo.gif').stat().st_size // 1024} KiB")
    finally:
        for proc in procs:
            proc.terminate()
            proc.wait()
        shutil.rmtree(videos, ignore_errors=True)


if __name__ == "__main__":
    prepare()
    run(False, record)
