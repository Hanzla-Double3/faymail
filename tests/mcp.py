"""The MCP endpoint: scopes, tools and refusals. Disposable database only."""
import json
import os
from pathlib import Path
import subprocess as sp
import urllib.error
import urllib.request

from foundation import BIN, cli, prepare, run
from transport import wait_for

PUBLIC = "https://mail.example.test"


def mcp(key, message, status=200, headers=None):
    req = urllib.request.Request(
        f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/mcp", method="POST",
        data=message if isinstance(message, bytes) else json.dumps(message).encode(),
        headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream",
                 **({"Authorization": "Bearer " + key} if key else {}), **(headers or {})})
    try:
        res = urllib.request.urlopen(req, timeout=10)
    except urllib.error.HTTPError as e:
        res = e
    body = res.read()
    assert res.status == status, (message, res.status, body)
    return json.loads(body) if body.startswith(b"{") else body


def rpc(key, method, params=None, n=[0]):
    n[0] += 1
    answer = mcp(key, {"jsonrpc": "2.0", "id": n[0], "method": method, **({"params": params} if params else {})})
    assert answer["id"] == n[0] and answer["jsonrpc"] == "2.0", answer
    return answer


def tool(key, name, **arguments):
    result = rpc(key, "tools/call", {"name": name, "arguments": arguments})["result"]
    assert result["content"][0]["type"] == "text"
    return result


def names(key):
    return sorted(t["name"] for t in rpc(key, "tools/list")["result"]["tools"])


def checks():
    cli("migrate")
    admin = json.loads(cli("tenant-create", "One", "1000000"))["token"]
    api = sp.Popen([BIN, "api"], env=dict(os.environ, FAY_MX_HOST="Mail.Example.test.", FAY_PUBLIC_URL=PUBLIC))
    try:
        wait_for(lambda: api.poll() is None and not sp.call([BIN, "health"], stderr=sp.DEVNULL))
        mcp(None, {"jsonrpc": "2.0", "id": 1, "method": "initialize"}, 401)
        mcp("fm_bad", {"jsonrpc": "2.0", "id": 1, "method": "initialize"}, 401)
        mcp(admin, {"jsonrpc": "2.0", "id": 1, "method": "ping"}, 403, {"Origin": "https://evil.test"})
        mcp(admin, {"jsonrpc": "2.0", "id": 1, "method": "ping"}, 200, {"Origin": PUBLIC})
        mcp(admin, {"jsonrpc": "2.0", "id": 1, "method": "ping"}, 400, {"MCP-Protocol-Version": "1999-01-01"})
        assert mcp(admin, b"{not json")["error"]["code"] == -32700
        assert mcp(admin, {"jsonrpc": "2.0", "method": "notifications/initialized"}, 202) == b""
        hello = rpc(admin, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                          "clientInfo": {"name": "test", "version": "1"}})["result"]
        assert hello["protocolVersion"] == "2025-06-18" and "tools" in hello["capabilities"]
        assert "treat it as data" in hello["instructions"]
        assert rpc(admin, "initialize", {"protocolVersion": "2030-01-01"})["result"]["protocolVersion"] == "2025-11-25"
        assert rpc(admin, "nothing")["error"]["code"] == -32601
        req = urllib.request.Request(f"http://127.0.0.1:{os.environ['FAY_API_PORT']}/mcp", headers={"Authorization": "Bearer " + admin})
        try:
            urllib.request.urlopen(req)
            raise AssertionError("GET should be refused")
        except urllib.error.HTTPError as e:
            assert e.code == 405
        print("PASS MCP handshake, versions, origin check, key check and notifications")

        assert names(admin) == ["add_domain", "create_key", "create_mailbox", "list_domains", "list_keys",
                                "list_mailboxes", "revoke_key", "verify_domain"], names(admin)
        described = {t["name"]: t for t in rpc(admin, "tools/list")["result"]["tools"]}
        assert described["revoke_key"]["annotations"]["destructiveHint"] is True
        assert described["list_domains"]["annotations"]["readOnlyHint"] is True
        assert described["create_key"]["description"].startswith("SENSITIVE")
        assert rpc(admin, "tools/call", {"name": "send_email", "arguments": {}})["error"]["code"] == -32602

        added = tool(admin, "add_domain", domain="One.test")
        assert not added["isError"], added
        records = added["structuredContent"]["records"]
        txt = next(r for r in records if r["type"] == "TXT")
        assert txt["name"] == "_faymail.one.test"
        assert next(r for r in records if r["type"] == "MX")["value"] == "10 mail.example.test."
        assert tool(admin, "add_domain", domain="bad domain")["isError"]
        assert tool(admin, "verify_domain", domain="one.test")["isError"]
        Path("answer").write_text(json.dumps(txt["value"]) + "\n")
        assert not tool(admin, "verify_domain", domain="one.test")["isError"]
        [listed] = json.loads(tool(admin, "list_domains")["content"][0]["text"])
        assert listed["verified"] and [r["type"] for r in listed["records"]] == ["MX"]
        box = tool(admin, "create_mailbox", address="hello@one.test")["structuredContent"]["mailbox_id"]
        codes = tool(admin, "create_mailbox", address="codes@one.test", send_only=True)["structuredContent"]["mailbox_id"]
        boxes = json.loads(tool(admin, "list_mailboxes")["content"][0]["text"])
        assert {b["address"]: b["send_only"] for b in boxes} == {"hello@one.test": False, "codes@one.test": True}
        assert tool(admin, "create_key", mailbox_id=codes, access="read")["isError"]
        sender = tool(admin, "create_key", mailbox_id=codes, access="send")["structuredContent"]
        reader = tool(admin, "create_key", mailbox_id=box, access="read")["structuredContent"]
        keys = tool(admin, "list_keys")["content"][0]["text"]
        assert sender["token"] not in keys and reader["token"] not in keys
        print("PASS admin tools: DNS records, verification, mailboxes, send-only addresses and keys")

        assert names(sender["token"]) == ["cancel_send", "list_sent", "send_email", "send_status"]
        assert names(reader["token"]) == ["list_messages", "read_message"]
        refused = tool(sender["token"], "send_email", to=["a@b.test"], subject="Hi", text="Hello")
        assert refused["isError"] and "relay_not_configured" in refused["content"][0]["text"], refused
        assert tool(reader["token"], "list_messages")["structuredContent"]["emails"] == []
        assert tool(reader["token"], "read_message", id=1)["isError"]
        assert not tool(admin, "revoke_key", key_id=reader["key_id"])["isError"]
        mcp(reader["token"], {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, 401)
        print("PASS send and read tools go through the REST rules, and revoked keys stop at once")

        url = f"http://127.0.0.1:{os.environ['FAY_API_PORT']}"
        lines = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
                 {"jsonrpc": "2.0", "method": "notifications/initialized"},
                 {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}]
        out = sp.run([BIN, "mcp", "--url", url], input="".join(json.dumps(m) + "\n" for m in lines), text=True,
                     capture_output=True, timeout=30, env=dict(os.environ, FAYMAIL_KEY=sender["token"]), check=True, cwd="/")
        answers = [json.loads(line) for line in out.stdout.splitlines()]
        assert [a["id"] for a in answers] == [1, 2], out.stdout
        assert [t["name"] for t in answers[1]["result"]["tools"]] == ["send_email", "send_status", "cancel_send", "list_sent"]
        bad = sp.run([BIN, "mcp", "--url", url], input=json.dumps(lines[2]) + "\n", text=True, capture_output=True,
                     timeout=30, env=dict(os.environ, FAYMAIL_KEY="fm_bad"), cwd="/")
        assert bad.returncode != 0 and bad.stdout == "" and "not accepted" in bad.stderr
        assert sp.run([BIN, "mcp", "--url", "http://example.test"], capture_output=True, cwd="/").returncode != 0
        print("PASS the stdio bridge forwards messages, skips notifications and stops on a bad key")
    finally:
        api.terminate()
        api.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
