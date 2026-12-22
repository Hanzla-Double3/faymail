"""The MCP endpoint: scopes, tools and refusals. Disposable database only."""
import json
import os
from pathlib import Path
import subprocess as sp
import urllib.error
import urllib.request

from foundation import BIN, call, cli, prepare, run
from inbox import deliver
from sending import sql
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


def threads(admin, box, sender):
    """Answering mail: threads, and one key that reads and sends for one mailbox."""
    both = tool(admin, "create_key", mailbox_id=box, access="read_send")["structuredContent"]["token"]
    assert names(both) == ["cancel_send", "list_messages", "list_sent", "read_message", "send_email", "send_status"]
    assert rpc(both, "tools/call", {"name": "list_keys", "arguments": {}})["error"]["code"] == -32602

    def fields(key):
        return next(t for t in rpc(key, "tools/list")["result"]["tools"] if t["name"] == "send_email")["inputSchema"]["properties"]
    assert "in_reply_to" in fields(both) and "in_reply_to" not in fields(sender)

    call(admin, "PUT", "admin/relay", {"provider": "resend", "password": "synthetic"})
    for head in ["Message-ID: <three@out.test>\r\nIn-Reply-To: <two@out.test>\r\nReferences: <one@out.test> <two@out.test>",
                 "Message-ID: <first@out.test>", "Message-ID: <Second@out.test>\r\nIn-Reply-To: <first@out.test>", "X-None: 1",
                 "Message-ID: <long@out.test>\r\nReferences:" + "".join(f"\r\n <n{n}@out.test>" for n in range(60))]:
        deliver(f"From: ann@out.test\r\nSubject: Question\r\n{head}\r\n\r\nHello?\r\n".encode(), to="hello@one.test")
    listed = tool(both, "list_messages")["structuredContent"]["emails"]
    assert [m["id"] for m in listed] == ["5", "4", "3", "2", "1"], listed
    assert tool(both, "read_message", id=1)["structuredContent"]["references"] == ["one@out.test", "two@out.test"]

    def answer(key, parent, name):
        return tool(key, "send_email", to=["ann@out.test"], subject="Re: Question", text="Yes.", in_reply_to=parent, idempotency_key=name)

    def thread(result):
        assert not result["isError"], result
        return json.loads(sql("SELECT jsonb_build_array(content->'in_reply_to',content->'references') FROM sends "
                              f"WHERE send_id='{result['structuredContent']['id']}'"))
    first = answer(both, 1, "a")
    assert thread(first) == ["three@out.test", ["one@out.test", "two@out.test", "three@out.test"]]
    assert answer(both, "1", "a")["structuredContent"]["id"] == first["structuredContent"]["id"]
    assert thread(answer(both, 2, "b")) == ["first@out.test", ["first@out.test"]]
    assert thread(answer(both, 3, "c")) == ["Second@out.test", ["first@out.test", "Second@out.test"]]
    long = thread(answer(both, 5, "d"))[1]
    assert long[0] == "n10@out.test" and long[-2:] == ["n59@out.test", "long@out.test"] and len(long) == 51
    sent = sql("SELECT count(*) FROM sends")
    # No Message-ID, no such message, not a message id, and a key that may not read.
    for key, parent, error in [(both, 4, "message_has_no_id"), (both, 99, "not_found"), (both, "<three@out.test>", "invalid_request"),
                               (both, 0, "invalid_request"), (sender, 1, "insufficient_scope")]:
        refused = answer(key, parent, "e")
        assert refused["isError"] and error in refused["content"][0]["text"], refused

    # The key opens its own mailbox only: ids count per mailbox, so another's message 1 is a different one.
    other = tool(admin, "create_mailbox", address="other@one.test")["structuredContent"]["mailbox_id"]
    theirs = tool(admin, "create_key", mailbox_id=other, access="read_send")["structuredContent"]["token"]
    assert tool(theirs, "list_messages")["structuredContent"]["emails"] == []
    assert "not_found" in answer(theirs, 1, "f")["content"][0]["text"]
    assert "not_found" in tool(theirs, "send_status", id=first["structuredContent"]["id"])["content"][0]["text"]
    assert sql("SELECT count(*) FROM sends") == sent
    call(both, "GET", "admin", status=403)
    assert not tool(both, "cancel_send", id=first["structuredContent"]["id"])["isError"]
    print("PASS one key reads and answers in the thread, for its own mailbox only, and a send key cannot name mail it may not read")


def checks():
    cli("migrate")
    admin = json.loads(cli("tenant-create", "One", "1000000"))["token"]
    api = sp.Popen([BIN, "api"], env=dict(os.environ, FAY_MX_HOST="Mail.Example.test.", FAY_PUBLIC_URL=PUBLIC))
    receiver = sp.Popen([BIN, "receive"])
    try:
        wait_for(lambda: Path(".local/sockets/inbox.sock").exists())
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
        assert tool(admin, "create_key", mailbox_id=codes, access="read_send")["isError"]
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
        threads(admin, box, sender["token"])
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
        for proc in (api, receiver):
            proc.terminate()
            proc.wait()


if __name__ == "__main__":
    prepare()
    run(False, checks)
