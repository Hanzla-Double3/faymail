"""Check local and S3-compatible storage with synthetic data and a disposable bucket."""
import os
from contextlib import contextmanager
from pathlib import Path
import subprocess as sp
import tempfile
import time
import urllib.request
import urllib.error

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/debug/faymail"
IMAGE = "adobe/s3mock@sha256:ab01a6946750f451ca215a47e91030695b260e4003b8a5a6201d25029b8fca92"


def check():
    sp.run(["cargo", "build", "--locked"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory() as tmp:
        os.chdir(tmp)
        env = {"PATH": os.environ["PATH"]}
        sp.run([BIN, "storage-check"], check=True, env=env)
        assert Path(".local/objects/mail").is_dir()
        assert not list(Path(".local/objects").rglob("*.eml"))
        with mock_s3() as config:
            env.update(config)
            endpoint = env["S3_ENDPOINT"]
            sp.run([BIN, "storage-check"], env=env, check=True)
            with urllib.request.urlopen(endpoint + "/faymail", timeout=5) as response:
                assert b".eml" not in response.read()
        os.chdir(ROOT)


@contextmanager
def mock_s3():
    env = {}
    container = sp.check_output([
        "docker", "run", "-d", "--rm", "-p", "127.0.0.1::9090",
        "-e", "COM_ADOBE_TESTING_S3MOCK_STORE_INITIAL_BUCKETS=faymail", IMAGE
    ], text=True).strip()
    try:
        address = sp.check_output(["docker", "port", container, "9090"], text=True).strip()
        endpoint = "http://" + address
        for _ in range(150):
            try:
                with urllib.request.urlopen(endpoint + "/faymail", timeout=1):
                    break
            except (OSError, urllib.error.URLError):
                time.sleep(.2)
        env.update(FAY_STORAGE="s3", S3_BUCKET="faymail", S3_ACCESS_KEY="test",
                   S3_SECRET_KEY="synthetic", S3_ENDPOINT=endpoint,
                   S3_PATH_STYLE="true", S3_REGION="us-east-1")
        yield env
    finally:
        sp.run(["docker", "stop", container], check=True)



if __name__ == "__main__":
    check()
